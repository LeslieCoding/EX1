use crate::models::Node;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const SAMPLE_WINDOW: usize = 40;
pub const MAX_TRACKED_NODES: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SelectionStrategy {
    #[default]
    Latency,
    Stable,
    Quality,
    Adaptive,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct QualitySample {
    #[serde(default)]
    pub at_ms: i64,
    #[serde(default)]
    pub success: bool,
    #[serde(default)]
    pub latency_ms: Option<u32>,
    #[serde(default)]
    pub throughput_mbps: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NodeQuality {
    #[serde(default)]
    pub samples: Vec<QualitySample>,
    #[serde(default)]
    pub consecutive_failures: u32,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct QualityScore {
    pub total: Option<f64>,
    pub confidence: f64,
    pub success_rate: Option<f64>,
    pub latency_p50_ms: Option<f64>,
    pub latency_p95_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub throughput_mbps: Option<f64>,
    pub stability: Option<f64>,
    pub samples: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchDecision {
    Switch,
    Confirm,
    Keep,
    Cooldown,
}

pub fn stable_node_id(namespace: &str, node: &Node) -> String {
    let mut hasher = Sha256::new();
    for part in [
        namespace,
        node.protocol.as_str(),
        node.server.as_str(),
        &node.port.to_string(),
        node.uuid.as_str(),
        node.host.as_str(),
        node.path.as_str(),
        node.fingerprint.as_str(),
        if node.tls { "tls" } else { "plain" },
        if node.insecure { "insecure" } else { "verified" },
    ] {
        hasher.update(part.as_bytes());
        hasher.update([0u8]);
    }
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    format!("node_{hex}")
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl NodeQuality {
    pub fn record(&mut self, sample: QualitySample) {
        if sample.success {
            self.consecutive_failures = 0;
        } else {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        }
        self.samples.push(sample);
        if self.samples.len() > SAMPLE_WINDOW {
            let overflow = self.samples.len() - SAMPLE_WINDOW;
            self.samples.drain(0..overflow);
        }
    }

    pub fn prune(&mut self, now_ms: i64, retention_hours: i64) {
        let cutoff = now_ms - retention_hours * 3_600_000;
        self.samples.retain(|sample| sample.at_ms >= cutoff);
    }

    pub fn latency_trend(&self, limit: usize) -> Vec<u32> {
        self.samples
            .iter()
            .rev()
            .filter(|sample| sample.success)
            .filter_map(|sample| sample.latency_ms)
            .take(limit)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    }

    pub fn score(&self, now_ms: i64) -> QualityScore {
        let now = now_ms;
        let mut sum_weight = 0.0;
        let mut success_weight = 0.0;
        let mut success_rate = 0.0;
        let mut latencies: Vec<(f64, f64)> = Vec::new();
        let mut throughput_sum = 0.0;
        let mut throughput_weight = 0.0;
        let mut throughput_count = 0usize;
        let mut stability_sum = 0.0;
        let mut stability_weight = 0.0;
        for sample in self.samples.iter().rev().take(SAMPLE_WINDOW) {
            let age_hours = ((now - sample.at_ms).max(0) as f64) / 3_600_000.0;
            let weight = 0.5f64.powf(age_hours / 24.0).max(0.02);
            sum_weight += weight;
            success_weight += weight;
            if sample.success { success_rate += weight; }
            let success_score = if sample.success { 1.0 } else { 0.0 };
            let streak_penalty = if sample.success {
                1.0
            } else {
                (1.0 / (1.0 + self.consecutive_failures as f64 * 0.5)).max(0.1)
            };
            stability_sum += weight * success_score * streak_penalty;
            stability_weight += weight;
            if sample.success {
                if let Some(latency) = sample.latency_ms {
                    latencies.push((latency as f64, weight));
                }
            }
            if let Some(throughput) = sample.throughput_mbps.filter(|value| *value > 0.0) {
                throughput_sum += weight * throughput;
                throughput_weight += weight;
                throughput_count += 1;
            }
        }
        let samples = self.samples.len();
        let success_rate = (sum_weight > 0.0).then(|| (success_rate / success_weight).clamp(0.0, 1.0));
        let stability = (stability_weight > 0.0).then(|| (stability_sum / stability_weight).clamp(0.0, 1.0));
        let latency_p50_ms = weighted_percentile(&mut latencies, 0.50);
        let latency_p95_ms = weighted_percentile(&mut latencies, 0.95);
        let jitter_ms = {
            let values: Vec<(f64, f64)> = self
                .samples
                .iter()
                .rev()
                .take(SAMPLE_WINDOW)
                .filter(|sample| sample.success)
                .filter_map(|sample| sample.latency_ms.map(|latency| (latency as f64, 1.0)))
                .collect();
            if values.len() >= 2 {
                let mean = values.iter().map(|(value, _)| *value).sum::<f64>() / values.len() as f64;
                let variance = values
                    .iter()
                    .map(|(value, _)| (*value - mean).powi(2))
                    .sum::<f64>()
                    / values.len() as f64;
                Some(variance.sqrt())
            } else {
                None
            }
        };
        let throughput_mbps = (throughput_count > 0 && throughput_weight > 0.0)
            .then(|| throughput_sum / throughput_weight);
        let confidence = (samples as f64 / 8.0).clamp(0.0, 1.0)
            * (sum_weight / 8.0).clamp(0.0, 1.0).max(0.15);
        // Weighted components: stability 30%, success 25%, latency 20%, throughput 15%, jitter 10%.
        let mut components: Vec<(f64, f64)> = Vec::new();
        if let Some(value) = stability { components.push((0.30, value)); }
        if let Some(value) = success_rate { components.push((0.25, value)); }
        if let Some(value) = latency_p50_ms {
            components.push((0.20, (1.0 - (value / 1000.0)).clamp(0.0, 1.0)));
        }
        if let Some(value) = throughput_mbps {
            components.push((0.15, (value / 20.0).clamp(0.0, 1.0)));
        }
        if let Some(value) = jitter_ms {
            components.push((0.10, (1.0 - (value / 300.0)).clamp(0.0, 1.0)));
        }
        let weight_sum: f64 = components.iter().map(|(weight, _)| *weight).sum();
        let total = if components.is_empty() || weight_sum <= 0.0 {
            None
        } else {
            Some(
                components
                    .iter()
                    .map(|(weight, value)| weight * value)
                    .sum::<f64>()
                    / weight_sum
                    * 100.0,
            )
        };
        QualityScore {
            total,
            confidence,
            success_rate,
            latency_p50_ms,
            latency_p95_ms,
            jitter_ms,
            throughput_mbps,
            stability,
            samples,
        }
    }
}

fn weighted_percentile(values: &mut Vec<(f64, f64)>, percentile: f64) -> Option<f64> {
    if values.is_empty() { return None; }
    values.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let total: f64 = values.iter().map(|(_, weight)| *weight).sum();
    if total <= 0.0 { return None; }
    let mut acc = 0.0;
    for (value, weight) in values.iter() {
        acc += *weight;
        if acc >= total * percentile {
            return Some(*value);
        }
    }
    values.last().map(|(value, _)| *value)
}

pub fn strategy_score(strategy: SelectionStrategy, score: &QualityScore) -> Option<f64> {
    match strategy {
        SelectionStrategy::Latency | SelectionStrategy::Adaptive => None,
        SelectionStrategy::Stable => {
            let mut components = Vec::new();
            if let Some(value) = score.stability { components.push((0.30, value)); }
            if let Some(value) = score.success_rate { components.push((0.25, value)); }
            if let Some(value) = score.jitter_ms {
                components.push((0.10, (1.0 - (value / 300.0)).clamp(0.0, 1.0)));
            }
            if components.is_empty() { return None; }
            let weight: f64 = components.iter().map(|(w, _)| *w).sum();
            let raw = components.iter().map(|(w, v)| w * v).sum::<f64>() / weight * 100.0;
            Some(raw * (0.35 + 0.65 * score.confidence))
        }
        SelectionStrategy::Quality => score.total.map(|total| total * (0.35 + 0.65 * score.confidence)),
    }
}

pub fn latency_value(delay_ms: u32) -> f64 {
    1000.0 / delay_ms.max(1) as f64
}

pub fn candidate_value(
    strategy: SelectionStrategy,
    node: &Node,
    delay: Option<u32>,
    namespace: &str,
    quality: &BTreeMap<String, NodeQuality>,
    now_ms: i64,
) -> Option<f64> {
    match strategy {
        SelectionStrategy::Latency => delay.map(latency_value),
        SelectionStrategy::Stable | SelectionStrategy::Quality => {
            let id = stable_node_id(namespace, node);
            let score = quality.get(&id)?.score(now_ms);
            let value = strategy_score(strategy, &score)?;
            Some(value * (0.5 + 0.5 * score.confidence))
        }
        SelectionStrategy::Adaptive => {
            let id = stable_node_id(namespace, node);
            let Some(score) = quality.get(&id).map(|samples| samples.score(now_ms)) else {
                return delay.map(latency_value);
            };
            if score.confidence >= 0.4 {
                let value = strategy_score(SelectionStrategy::Quality, &score)?;
                Some(value * (0.5 + 0.5 * score.confidence))
            } else {
                delay.map(latency_value)
            }
        }
    }
}

pub fn choose_best(
    strategy: SelectionStrategy,
    candidates: &[(Node, Option<u32>)],
    namespace: &str,
    quality: &BTreeMap<String, NodeQuality>,
    now_ms: i64,
) -> Option<(String, Option<u32>, Option<f64>)> {
    let strategy = match strategy {
        SelectionStrategy::Adaptive => {
            let sufficient = candidates.iter().any(|(node, _)| {
                quality
                    .get(&stable_node_id(namespace, node))
                    .map(|samples| samples.score(now_ms).confidence >= 0.4)
                    .unwrap_or(false)
            });
            if sufficient {
                SelectionStrategy::Quality
            } else {
                SelectionStrategy::Latency
            }
        }
        other => other,
    };
    if strategy == SelectionStrategy::Latency {
        return candidates
            .iter()
            .filter_map(|(node, delay)| delay.map(|delay| (node.name.clone(), Some(delay), None)))
            .filter(|(_, delay, _)| delay.unwrap_or(0) > 0)
            .min_by_key(|(_, delay, _)| delay.unwrap_or(u32::MAX));
    }
    let mut best: Option<(String, Option<u32>, Option<f64>, f64)> = None;
    for (node, delay) in candidates {
        let Some(effective) = candidate_value(strategy, node, *delay, namespace, quality, now_ms) else {
            continue;
        };
        if best.as_ref().is_none_or(|(_, _, _, current)| effective > *current) {
            best = Some((node.name.clone(), *delay, Some(effective), effective));
        }
    }
    if let Some((name, delay, score, _)) = best {
        return Some((name, delay, score));
    }
    choose_best(SelectionStrategy::Latency, candidates, namespace, quality, now_ms)
}

pub fn should_defer_switch(manual: bool, current_healthy: bool, transfer_active: bool) -> bool {
    !manual && current_healthy && transfer_active
}

#[derive(Debug, Clone, Copy)]
pub struct SwitchPolicy {
    pub min_gain_percent: f64,
    pub confirmations: u32,
    pub min_resident_secs: u64,
    pub cooldown_secs: u64,
}

impl Default for SwitchPolicy {
    fn default() -> Self {
        Self {
            min_gain_percent: 10.0,
            confirmations: 2,
            min_resident_secs: 300,
            cooldown_secs: 900,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SwitchDecider {
    pub pending_name: Option<String>,
    pub pending_count: u32,
    pub last_switch_at_ms: Option<i64>,
}

impl SwitchDecider {
    pub fn reset_pending(&mut self) {
        self.pending_name = None;
        self.pending_count = 0;
    }

    pub fn evaluate(
        &mut self,
        policy: SwitchPolicy,
        now_ms: i64,
        current_name: &str,
        current_value: Option<f64>,
        current_healthy: bool,
        best_name: &str,
        best_value: Option<f64>,
        manual: bool,
    ) -> SwitchDecision {
        if best_name == current_name {
            self.reset_pending();
            return SwitchDecision::Keep;
        }
        if manual {
            self.reset_pending();
            return SwitchDecision::Switch;
        }
        if !current_healthy {
            if self.pending_name.as_deref() == Some(best_name) {
                self.pending_count = self.pending_count.saturating_add(1);
            } else {
                self.pending_name = Some(best_name.to_owned());
                self.pending_count = 1;
            }
            if self.pending_count >= 1 {
                self.reset_pending();
                return SwitchDecision::Switch;
            }
            return SwitchDecision::Confirm;
        }
        if let Some(last) = self.last_switch_at_ms {
            let elapsed = (now_ms - last).max(0) as u64 / 1000;
            if elapsed < policy.min_resident_secs || elapsed < policy.cooldown_secs {
                return SwitchDecision::Cooldown;
            }
        }
        let Some(best_value) = best_value else { return SwitchDecision::Keep; };
        let Some(current_value) = current_value else { return SwitchDecision::Keep; };
        let gain = if current_value > 0.0 {
            (best_value - current_value) / current_value * 100.0
        } else {
            100.0
        };
        if gain < policy.min_gain_percent {
            self.reset_pending();
            return SwitchDecision::Keep;
        }
        if self.pending_name.as_deref() == Some(best_name) {
            self.pending_count = self.pending_count.saturating_add(1);
        } else {
            self.pending_name = Some(best_name.to_owned());
            self.pending_count = 1;
        }
        if self.pending_count >= policy.confirmations {
            self.reset_pending();
            SwitchDecision::Switch
        } else {
            SwitchDecision::Confirm
        }
    }

    pub fn note_switch(&mut self, now_ms: i64) {
        self.last_switch_at_ms = Some(now_ms);
        self.reset_pending();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, server: &str) -> Node {
        Node {
            name: name.into(),
            server: server.into(),
            port: 443,
            protocol: "vless".into(),
            uuid: "secret-uuid".into(),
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
    fn stable_id_is_namespace_scoped_and_name_independent() {
        let first = stable_node_id("sub-a", &node("A", "1.2.3.4"));
        let renamed = stable_node_id("sub-a", &node("Renamed", "1.2.3.4"));
        let other_sub = stable_node_id("sub-b", &node("A", "1.2.3.4"));
        let changed = stable_node_id("sub-a", &node("A", "1.2.3.5"));
        assert_eq!(first, renamed);
        assert_ne!(first, other_sub);
        assert_ne!(first, changed);
        assert!(!first.contains("secret-uuid"));
        assert_eq!(first.len(), "node_".len() + 16);
    }

    #[test]
    fn missing_metrics_are_renormalized_and_low_samples_lower_confidence() {
        let now = 1_000_000_000i64;
        let mut empty = NodeQuality::default();
        assert_eq!(empty.score(now).total, None);
        empty.record(QualitySample { at_ms: now, success: true, latency_ms: Some(200), throughput_mbps: None });
        let one = empty.score(now);
        assert!(one.total.is_some());
        assert!(one.throughput_mbps.is_none());
        assert!(one.confidence < 0.5);
        let mut many = NodeQuality::default();
        for index in 0..10 {
            many.record(QualitySample {
                at_ms: now - index * 60_000,
                success: index != 9,
                latency_ms: Some((180 + index * 10) as u32),
                throughput_mbps: None,
            });
        }
        let score = many.score(now);
        assert!(score.success_rate.unwrap() < 1.0);
        assert!(score.latency_p50_ms.is_some());
        assert!(score.latency_p95_ms.unwrap() >= score.latency_p50_ms.unwrap());
        assert!(score.confidence > one.confidence);
    }

    #[test]
    fn switch_policy_requires_gain_confirmation_residency_and_manual_bypasses() {
        let policy = SwitchPolicy::default();
        let mut decider = SwitchDecider::default();
        let now = 10_000_000i64;
        assert_eq!(
            decider.evaluate(policy, now, "current", Some(100.0), true, "best", Some(105.0), false),
            SwitchDecision::Keep
        );
        assert_eq!(
            decider.evaluate(policy, now, "current", Some(100.0), true, "best", Some(130.0), false),
            SwitchDecision::Confirm
        );
        assert_eq!(
            decider.evaluate(policy, now, "current", Some(100.0), true, "best", Some(130.0), false),
            SwitchDecision::Switch
        );
        decider.note_switch(now);
        assert_eq!(
            decider.evaluate(policy, now + 60_000, "current", Some(100.0), true, "best", Some(150.0), false),
            SwitchDecision::Cooldown
        );
        assert_eq!(
            decider.evaluate(policy, now + 60_000, "current", Some(100.0), true, "best", Some(150.0), true),
            SwitchDecision::Switch
        );
        decider.reset_pending();
        assert_eq!(
            decider.evaluate(policy, now + 1_000_000, "current", None, false, "best", Some(50.0), false),
            SwitchDecision::Switch
        );
    }

    #[test]
    fn quality_strategy_prefers_historical_stable_node_over_fast_flaky_node() {
        let now = 2_000_000_000i64;
        let fast = node("fast", "1.1.1.1");
        let stable = node("stable", "2.2.2.2");
        let mut quality = BTreeMap::new();
        let fast_id = stable_node_id("sub", &fast);
        let stable_id = stable_node_id("sub", &stable);
        let mut fast_quality = NodeQuality::default();
        for index in 0..10 {
            fast_quality.record(QualitySample {
                at_ms: now - index * 60_000,
                success: index % 3 != 0,
                latency_ms: Some(80),
                throughput_mbps: None,
            });
        }
        quality.insert(fast_id, fast_quality);
        let mut stable_quality = NodeQuality::default();
        for index in 0..10 {
            stable_quality.record(QualitySample {
                at_ms: now - index * 60_000,
                success: true,
                latency_ms: Some(180),
                throughput_mbps: None,
            });
        }
        quality.insert(stable_id, stable_quality);
        let candidates = vec![(fast.clone(), Some(80)), (stable.clone(), Some(180))];
        let latency = choose_best(SelectionStrategy::Latency, &candidates, "sub", &quality, now).unwrap();
        assert_eq!(latency.0, "fast");
        let quality_best = choose_best(SelectionStrategy::Quality, &candidates, "sub", &quality, now).unwrap();
        assert_eq!(quality_best.0, "stable");
        let stable_best = choose_best(SelectionStrategy::Stable, &candidates, "sub", &quality, now).unwrap();
        assert_eq!(stable_best.0, "stable");
    }

    #[test]
    fn adaptive_strategy_falls_back_to_latency_until_confidence_is_sufficient() {
        let now = 3_000_000_000i64;
        let fast = node("fast", "1.1.1.1");
        let stable = node("stable", "2.2.2.2");
        let mut quality = BTreeMap::new();
        let candidates = vec![(fast.clone(), Some(60)), (stable.clone(), Some(140))];
        assert_eq!(
            choose_best(SelectionStrategy::Adaptive, &candidates, "sub", &quality, now)
                .unwrap()
                .0,
            "fast"
        );
        let mut stable_quality = NodeQuality::default();
        for index in 0..16 {
            stable_quality.record(QualitySample {
                at_ms: now - index * 60_000,
                success: true,
                latency_ms: Some(140),
                throughput_mbps: None,
            });
        }
        quality.insert(stable_node_id("sub", &stable), stable_quality);
        let mut fast_quality = NodeQuality::default();
        for index in 0..16 {
            fast_quality.record(QualitySample {
                at_ms: now - index * 60_000,
                success: index % 2 == 0,
                latency_ms: Some(60),
                throughput_mbps: None,
            });
        }
        quality.insert(stable_node_id("sub", &fast), fast_quality);
        assert_eq!(
            choose_best(SelectionStrategy::Adaptive, &candidates, "sub", &quality, now)
                .unwrap()
                .0,
            "stable"
        );
    }

    #[test]
    fn active_transfer_defers_only_non_urgent_automatic_switches() {
        assert!(should_defer_switch(false, true, true));
        assert!(!should_defer_switch(true, true, true));
        assert!(!should_defer_switch(false, false, true));
        assert!(!should_defer_switch(false, true, false));
        let mut quality = NodeQuality::default();
        quality.record(QualitySample { at_ms: 1, success: true, latency_ms: Some(100), throughput_mbps: None });
        quality.record(QualitySample { at_ms: 2, success: true, latency_ms: Some(200), throughput_mbps: None });
        assert_eq!(quality.latency_trend(8), vec![100, 200]);
    }
}
