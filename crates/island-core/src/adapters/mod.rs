pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod deepseek;
pub mod herdr_orca;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Sanitize display text for UI labels, titles, and short chips:
/// - rejects/strips raw JSON payloads (e.g. `{"risk_level":...}`)
/// - strips markdown syntax (headings, bold/italic, code fences/backticks, links, blockquotes, list bullets)
/// - collapses newlines and repeated whitespace into single spaces
/// - truncates cleanly by Unicode scalar (character) count so Chinese counts per character
pub fn clean_display_text(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || max_chars == 0 {
        return String::new();
    }

    // Reject raw JSON objects/arrays so internal tool/guardian JSON never leaks to the UI
    if (trimmed.starts_with('{') && trimmed.contains("\":"))
        || (trimmed.starts_with('[') && (trimmed.contains("{\"") || trimmed.ends_with(']')))
    {
        if serde_json::from_str::<serde_json::Value>(trimmed).is_ok()
            || trimmed.starts_with("{\"")
        {
            return String::new();
        }
    }

    // Strip fenced code blocks and collapse lines into clean prose
    let mut in_fence = false;
    let mut parts: Vec<String> = Vec::new();
    for line in trimmed.lines() {
        let l = line.trim();
        if l.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || l.is_empty() {
            continue;
        }
        // Skip pure horizontal rules or markdown table dividers
        if l.chars().all(|c| matches!(c, '-' | '=' | '*' | '|' | ':' | ' ')) {
            continue;
        }
        let mut s = l.to_string();
        // Strip leading blockquote / heading / list markers
        loop {
            let before = s.clone();
            let t = s.trim_start();
            if let Some(rest) = t.strip_prefix('#') {
                s = rest.trim_start_matches('#').trim_start().to_string();
            } else if let Some(rest) = t.strip_prefix('>') {
                s = rest.trim_start().to_string();
            } else if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")).or_else(|| t.strip_prefix("+ ")) {
                s = rest.trim_start().to_string();
            } else {
                break;
            }
            if s == before {
                break;
            }
        }
        let s = strip_inline_markdown(&s);
        let s = s.trim();
        if !s.is_empty() {
            parts.push(s.to_string());
        }
    }

    let joined = parts.join(" ");
    let collapsed: String = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return String::new();
    }

    // Re-check after stripping markdown fences in case a fenced JSON block was unwrapped
    if collapsed.starts_with("{\"") && collapsed.contains("\":") {
        return String::new();
    }

    let chars: Vec<char> = collapsed.chars().collect();
    if chars.len() <= max_chars {
        collapsed
    } else if max_chars <= 1 {
        "…".to_string()
    } else {
        let mut out: String = chars[..max_chars - 1].iter().collect();
        out.push('…');
        out
    }
}

fn strip_inline_markdown(s: &str) -> String {
    // Convert markdown links/images: ![alt](url) or [text](url) -> alt/text
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        // Handle ![alt](url) or [text](url)
        if chars[i] == '[' || (chars[i] == '!' && i + 1 < chars.len() && chars[i + 1] == '[') {
            let start_bracket = if chars[i] == '!' { i + 1 } else { i };
            if let Some(close_bracket) = chars[start_bracket + 1..].iter().position(|&c| c == ']') {
                let close_idx = start_bracket + 1 + close_bracket;
                if close_idx + 1 < chars.len() && chars[close_idx + 1] == '(' {
                    if let Some(close_paren) = chars[close_idx + 2..].iter().position(|&c| c == ')') {
                        let label: String = chars[start_bracket + 1..close_idx].iter().collect();
                        out.push_str(&label);
                        i = close_idx + 2 + close_paren + 1;
                        continue;
                    }
                }
            }
        }
        // Strip backticks and emphasis markers
        let c = chars[i];
        if matches!(c, '`' | '*' | '~') {
            i += 1;
            continue;
        }
        // Strip double underscores `__` while preserving snake_case identifiers
        if c == '_' && i + 1 < chars.len() && chars[i + 1] == '_' {
            i += 2;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Truncate and sanitize text cleanly by Unicode scalar count for compact UI labels.
pub fn clip_text(s: &str, max_chars: usize) -> String {
    clean_display_text(s, max_chars)
}

/// Parse an RFC3339 timestamp string, falling back to `Utc::now()`.
pub fn parse_rfc3339_or_now(raw: Option<&str>) -> DateTime<Utc> {
    raw.and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(Utc::now)
}

/// Parse Unix epoch milliseconds, falling back to `Utc::now()`.
pub fn parse_epoch_ms_or_now(ms: Option<i64>) -> DateTime<Utc> {
    ms.and_then(DateTime::from_timestamp_millis)
        .unwrap_or_else(Utc::now)
}

// ---------- Format Drift Detection ----------

const DRIFT_WINDOW: usize = 20;
const DRIFT_MIN_SAMPLES: usize = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarnessDriftStatus {
    pub harness: String,
    pub known_recent: usize,
    pub unknown_recent: usize,
    pub drifted: bool,
    pub unknown_samples: Vec<String>,
}

#[derive(Default)]
struct HarnessDriftEntry {
    /// Ring buffer of recent outcomes: true = known, false = unknown
    recent: Vec<bool>,
    unknown_samples: Vec<String>,
}

fn drift_registry() -> &'static Mutex<HashMap<String, HarnessDriftEntry>> {
    static REG: OnceLock<Mutex<HashMap<String, HarnessDriftEntry>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn record_known_event(harness: &str) {
    let key = harness.to_ascii_lowercase();
    let mut map = drift_registry().lock().unwrap();
    let entry = map.entry(key).or_default();
    entry.recent.push(true);
    if entry.recent.len() > DRIFT_WINDOW {
        entry.recent.remove(0);
    }
}

pub fn record_unknown_event(harness: &str, event_type: &str) {
    let key = harness.to_ascii_lowercase();
    let mut map = drift_registry().lock().unwrap();
    let entry = map.entry(key).or_default();
    entry.recent.push(false);
    if entry.recent.len() > DRIFT_WINDOW {
        entry.recent.remove(0);
    }
    let sample = event_type.trim();
    if !sample.is_empty()
        && entry.unknown_samples.len() < 8
        && !entry.unknown_samples.iter().any(|s| s == sample)
    {
        entry.unknown_samples.push(sample.to_string());
    }
}

pub fn is_harness_drifted(harness: &str) -> bool {
    let key = harness.to_ascii_lowercase();
    let map = drift_registry().lock().unwrap();
    let Some(entry) = map.get(&key) else {
        return false;
    };
    let total = entry.recent.len();
    if total < DRIFT_MIN_SAMPLES {
        return false;
    }
    let known = entry.recent.iter().filter(|&&k| k).count();
    known == 0
}

pub fn drift_report() -> Vec<HarnessDriftStatus> {
    let map = drift_registry().lock().unwrap();
    let mut out = Vec::new();
    for (harness, entry) in map.iter() {
        let known_recent = entry.recent.iter().filter(|&&k| k).count();
        let unknown_recent = entry.recent.len() - known_recent;
        let drifted = entry.recent.len() >= DRIFT_MIN_SAMPLES && known_recent == 0;
        out.push(HarnessDriftStatus {
            harness: harness.clone(),
            known_recent,
            unknown_recent,
            drifted,
            unknown_samples: entry.unknown_samples.clone(),
        });
    }
    out.sort_by(|a, b| a.harness.cmp(&b.harness));
    out
}

pub fn reset_drift_tracker() {
    let mut map = drift_registry().lock().unwrap();
    map.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_display_text_strips_markdown_json_newlines_and_counts_cjk_chars() {
        assert_eq!(
            clean_display_text("## **完成** `foo_bar` [链接](https://example.com)\n第二行", 30),
            "完成 foo_bar 链接 第二行"
        );
        assert_eq!(
            clean_display_text(r#"{"risk_level":"low","rationale":"ok"}"#, 20),
            ""
        );
        assert_eq!(clean_display_text("一二三四五六七八九十", 5), "一二三四…");
    }

    #[test]
    fn drift_tracker_flags_all_unknown_recent_window_and_clears_on_known() {
        reset_drift_tracker();
        record_unknown_event("test_harness", "v99_weird");
        record_unknown_event("test_harness", "v99_other");
        assert!(!is_harness_drifted("test_harness")); // < 3 samples
        record_unknown_event("test_harness", "v99_third");
        assert!(is_harness_drifted("test_harness"));
        record_known_event("test_harness");
        assert!(!is_harness_drifted("test_harness"));
    }
}
