//! 零依赖轻量 Protobuf Wire 读取器（解析 Antigravity `gen_metadata` / `steps.metadata`）。

use base64::Engine;

#[derive(Clone, Debug, Default)]
pub struct ParsedGenMetadata {
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub step_indices: Vec<(i64, i64)>,
}

#[derive(Clone, Debug, Default)]
pub struct ParsedStepMetadata {
    pub began_ms: Option<i64>,
    pub first_ms: Option<i64>,
    pub ended_ms: Option<i64>,
    pub uncached_input: i64,
    pub output: i64,
    pub cache_write: i64,
    pub cache_read: i64,
    pub response_id: String,
    pub gen_idx: Option<i64>,
}

#[derive(Clone, Copy)]
enum WireValue<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Other,
}

pub(crate) fn decode_varint(buf: &[u8]) -> Option<(u64, usize)> {
    let mut val = 0u64;
    let mut shift = 0u32;
    for (idx, &byte) in buf.iter().take(10).enumerate() {
        val |= u64::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            return Some((val, idx + 1));
        }
        shift += 7;
    }
    None
}

fn iter_fields(mut buf: &[u8]) -> Vec<(u32, WireValue<'_>)> {
    let mut out = Vec::new();
    while !buf.is_empty() {
        let Some((tag, consumed)) = decode_varint(buf) else {
            break;
        };
        buf = &buf[consumed..];
        let wire_type = (tag & 0x07) as u8;
        let field_num = (tag >> 3) as u32;
        if field_num == 0 {
            break;
        }
        match wire_type {
            0 => {
                let Some((val, n)) = decode_varint(buf) else {
                    break;
                };
                buf = &buf[n..];
                out.push((field_num, WireValue::Varint(val)));
            }
            1 => {
                if buf.len() < 8 {
                    break;
                }
                buf = &buf[8..];
                out.push((field_num, WireValue::Other));
            }
            2 => {
                let Some((len_u64, n)) = decode_varint(buf) else {
                    break;
                };
                buf = &buf[n..];
                let Ok(len) = usize::try_from(len_u64) else {
                    break;
                };
                if buf.len() < len {
                    break;
                }
                let slice = &buf[..len];
                buf = &buf[len..];
                out.push((field_num, WireValue::Bytes(slice)));
            }
            5 => {
                if buf.len() < 4 {
                    break;
                }
                buf = &buf[4..];
                out.push((field_num, WireValue::Other));
            }
            _ => break,
        }
    }
    out
}

pub fn parse_timestamp_ms(data: &[u8]) -> Option<i64> {
    let mut secs = 0i64;
    let mut nanos = 0i64;
    for (field, val) in iter_fields(data) {
        if let WireValue::Varint(raw) = val {
            match field {
                1 => secs = raw as i64,
                2 => nanos = raw as i64,
                _ => {}
            }
        }
    }
    if secs <= 0 {
        return None;
    }
    Some(secs.saturating_mul(1000).saturating_add(nanos / 1_000_000))
}

pub fn strip_gemini_deployment_suffix(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    if lower.starts_with("gemini-")
        && bytes.len() > 9
        && bytes[bytes.len() - 2] == b'-'
        && bytes[bytes.len() - 1].is_ascii_lowercase()
    {
        return trimmed[..trimmed.len() - 2].to_string();
    }
    trimmed.to_string()
}

pub fn canonical_reasoning_level(raw: &str) -> Option<&'static str> {
    let normalized: String = raw
        .trim()
        .chars()
        .filter(|ch| !matches!(ch, ' ' | '-' | '_' | '\t'))
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    match normalized.as_str() {
        "off" => Some("off"),
        "none" => Some("none"),
        "minimal" => Some("minimal"),
        "xlow" | "extralow" => Some("xlow"),
        "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "extrahigh" => Some("xhigh"),
        "max" => Some("max"),
        "ultra" => Some("ultra"),
        _ => None,
    }
}

pub fn extract_reasoning_from_display_label(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), None);
    }
    let (inner_trimmed, open_char) = if let Some(rest) = trimmed.strip_suffix(')') {
        (rest, '(')
    } else if let Some(rest) = trimmed.strip_suffix('）') {
        (rest, '（')
    } else {
        return (trimmed.to_string(), None);
    };
    let Some(open_pos) = inner_trimmed.rfind(open_char) else {
        return (trimmed.to_string(), None);
    };
    let inside = &inner_trimmed[open_pos + open_char.len_utf8()..];
    let Some(level) = canonical_reasoning_level(inside) else {
        return (trimmed.to_string(), None);
    };
    let base = inner_trimmed[..open_pos].trim_end();
    if base.is_empty() {
        return (trimmed.to_string(), Some(level.to_string()));
    }
    (base.to_string(), Some(level.to_string()))
}

pub fn split_model_effort_suffix(raw: &str, allow_max: bool) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), None);
    }
    let lower = trimmed.to_ascii_lowercase();
    const SUFFIXES: &[(&str, &str, bool)] = &[
        ("-extra-high", "xhigh", false),
        ("_extra_high", "xhigh", false),
        ("-extra_high", "xhigh", false),
        ("_extra-high", "xhigh", false),
        ("-extra-low", "xlow", false),
        ("_extra_low", "xlow", false),
        ("-extra_low", "xlow", false),
        ("_extra-low", "xlow", false),
        ("-minimal", "minimal", false),
        ("_minimal", "minimal", false),
        ("-xhigh", "xhigh", false),
        ("_xhigh", "xhigh", false),
        ("-medium", "medium", false),
        ("_medium", "medium", false),
        ("-xlow", "xlow", false),
        ("_xlow", "xlow", false),
        ("-high", "high", false),
        ("_high", "high", false),
        ("-low", "low", false),
        ("_low", "low", false),
        ("-max", "max", true),
        ("_max", "max", true),
    ];
    for &(suffix, level, requires_allow_max) in SUFFIXES {
        if requires_allow_max && !allow_max {
            continue;
        }
        if lower.ends_with(suffix) {
            let base = trimmed[..trimmed.len() - suffix.len()].trim_end_matches(['-', '_']);
            let looks_like_model = base.len() >= 2
                && (base.contains('-')
                    || base.contains('_')
                    || base.contains('.')
                    || base.chars().any(|ch| ch.is_ascii_digit()));
            if looks_like_model {
                return (base.to_string(), Some(level.to_string()));
            }
        }
    }
    (trimmed.to_string(), None)
}

pub(crate) fn parse_kv_entry(data: &[u8]) -> Option<(String, String)> {
    let mut key = None;
    let mut val = None;
    for (field, value) in iter_fields(data) {
        if let WireValue::Bytes(bytes) = value {
            let text = std::str::from_utf8(bytes).ok()?.to_string();
            match field {
                1 => key = Some(text),
                2 => val = Some(text),
                _ => {}
            }
        }
    }
    Some((key?, val.unwrap_or_default()))
}

fn iter_fields_strict(mut buf: &[u8]) -> Option<Vec<(u32, WireValue<'_>)>> {
    let mut out = Vec::new();
    while !buf.is_empty() {
        let (tag, consumed) = decode_varint(buf)?;
        buf = &buf[consumed..];
        let wire_type = (tag & 0x07) as u8;
        let field_num = (tag >> 3) as u32;
        if field_num == 0 || field_num > 1000 {
            return None;
        }
        match wire_type {
            0 => {
                let (val, n) = decode_varint(buf)?;
                buf = &buf[n..];
                out.push((field_num, WireValue::Varint(val)));
            }
            1 => {
                if buf.len() < 8 {
                    return None;
                }
                buf = &buf[8..];
                out.push((field_num, WireValue::Other));
            }
            2 => {
                let (len_u64, n) = decode_varint(buf)?;
                buf = &buf[n..];
                let len = usize::try_from(len_u64).ok()?;
                if buf.len() < len {
                    return None;
                }
                let slice = &buf[..len];
                buf = &buf[len..];
                out.push((field_num, WireValue::Bytes(slice)));
            }
            5 => {
                if buf.len() < 4 {
                    return None;
                }
                buf = &buf[4..];
                out.push((field_num, WireValue::Other));
            }
            _ => return None,
        }
    }
    Some(out)
}

fn is_clean_metadata_text(text: &str, max_len: usize) -> bool {
    !text.is_empty()
        && text.len() <= max_len
        && !text.chars().any(|ch| ch.is_control())
}

fn parse_kv_entry_strict(data: &[u8]) -> Option<(String, String)> {
    let fields = iter_fields_strict(data)?;
    if fields.is_empty() {
        return None;
    }
    let mut key = None;
    let mut val = None;
    for (field, value) in fields {
        let WireValue::Bytes(bytes) = value else {
            return None;
        };
        let text = std::str::from_utf8(bytes).ok()?;
        match field {
            1 => {
                if !is_clean_metadata_text(text, 128) {
                    return None;
                }
                key = Some(text.to_string());
            }
            2 => {
                if !text.is_empty() && !is_clean_metadata_text(text, 512) {
                    return None;
                }
                val = Some(text.to_string());
            }
            _ => return None,
        }
    }
    Some((key?, val.unwrap_or_default()))
}

fn is_known_gen_kv_key(key: &str) -> bool {
    matches!(
        key,
        "last_step_index"
            | "cascade_id"
            | "trajectory_id"
            | "request_id"
            | "model_enum"
            | "root_cascade_id"
            | "trajectory_source"
            | "last_execution_id"
            | "used_claude"
    )
}

pub(crate) fn finalize_gen_metadata(
    f19: Option<String>,
    f21: Option<String>,
    f22: Option<String>,
    step_indices: Vec<(i64, i64)>,
) -> ParsedGenMetadata {
    let mut result = ParsedGenMetadata {
        model: None,
        reasoning: None,
        step_indices,
    };

    let f21_parsed = f21.as_deref().map(extract_reasoning_from_display_label);
    let f22_parsed = f22.as_deref().map(extract_reasoning_from_display_label);
    let label_reasoning = f21_parsed
        .as_ref()
        .and_then(|(_, level)| level.clone())
        .or_else(|| f22_parsed.as_ref().and_then(|(_, level)| level.clone()));

    if let Some(raw_model) = f19 {
        let deploy_stripped = strip_gemini_deployment_suffix(&raw_model);
        let (base, suffix_level) = split_model_effort_suffix(
            &deploy_stripped,
            label_reasoning.as_deref() == Some("max"),
        );
        if suffix_level.is_some() {
            result.model = Some(base);
        } else {
            result.model = Some(raw_model);
        }
        result.reasoning = label_reasoning.or(suffix_level);
    } else if let Some((base, level)) = f21_parsed {
        result.model = (!base.is_empty()).then_some(base);
        result.reasoning = level.or(label_reasoning);
    } else if let Some((base, level)) = f22_parsed {
        result.model = (!base.is_empty()).then_some(base);
        result.reasoning = level;
    }
    result
}

pub fn parse_gen_metadata(gen_idx: i64, data: &[u8]) -> ParsedGenMetadata {
    let outer = iter_fields(data);
    let mut inner_slices = Vec::new();
    for (field, value) in &outer {
        if *field == 1 {
            if let WireValue::Bytes(bytes) = value {
                inner_slices.push(*bytes);
            }
        }
    }
    let target_fields = if !inner_slices.is_empty() {
        inner_slices.into_iter().flat_map(iter_fields).collect::<Vec<_>>()
    } else {
        outer
    };

    let mut f19: Option<String> = None;
    let mut f21: Option<String> = None;
    let mut f22: Option<String> = None;
    let mut step_indices: Vec<(i64, i64)> = Vec::new();

    for (field, value) in target_fields {
        if let WireValue::Bytes(bytes) = value {
            match field {
                19 => {
                    if let Ok(text) = std::str::from_utf8(bytes) {
                        let s = text.trim();
                        if !s.is_empty() {
                            f19 = Some(s.to_string());
                        }
                    }
                }
                21 => {
                    if let Ok(text) = std::str::from_utf8(bytes) {
                        let s = text.trim();
                        if !s.is_empty() {
                            f21 = Some(s.to_string());
                        }
                    }
                }
                22 => {
                    if let Ok(text) = std::str::from_utf8(bytes) {
                        let s = text.trim();
                        if !s.is_empty() {
                            f22 = Some(s.to_string());
                        }
                    }
                }
                20 => {
                    if let Some((key, val)) = parse_kv_entry(bytes) {
                        if key == "last_step_index" {
                            if let Ok(idx) = val.trim().parse::<i64>() {
                                step_indices.push((idx + 1, gen_idx));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    finalize_gen_metadata(f19, f21, f22, step_indices)
}

/// 从超大 `gen_metadata.data` 的尾部切片中严格提取字段 19/20/21/22。
/// 仅当候选起点到切片末尾能零残余完整按 Protobuf 解码、且所有 KV 与模型文案合法时才采纳；
/// 否则返回 `None` 交由流式分块解析器兜底。
pub(crate) fn parse_gen_metadata_tail(gen_idx: i64, tail: &[u8]) -> Option<ParsedGenMetadata> {
    if tail.len() < 4 {
        return None;
    }
    let mut best: Option<(usize, ParsedGenMetadata)> = None;

    for pos in 0..tail.len().saturating_sub(2) {
        let pair = [tail[pos], tail[pos + 1]];
        if !matches!(pair, [0x9a, 0x01] | [0xa2, 0x01] | [0xaa, 0x01] | [0xb2, 0x01]) {
            continue;
        }
        let Some(fields) = iter_fields_strict(&tail[pos..]) else {
            continue;
        };
        if fields.iter().any(|(fn_num, _)| *fn_num < 19) {
            continue;
        }

        let mut f19: Option<String> = None;
        let mut f21: Option<String> = None;
        let mut f22: Option<String> = None;
        let mut step_indices: Vec<(i64, i64)> = Vec::new();
        let mut known_kv_hits = 0usize;
        let mut valid = true;

        for (field, value) in fields {
            let WireValue::Bytes(bytes) = value else {
                continue;
            };
            match field {
                19 | 21 | 22 => {
                    let Ok(text) = std::str::from_utf8(bytes) else {
                        valid = false;
                        break;
                    };
                    let s = text.trim();
                    if !is_clean_metadata_text(s, 200) {
                        valid = false;
                        break;
                    }
                    match field {
                        19 => f19 = Some(s.to_string()),
                        21 => f21 = Some(s.to_string()),
                        22 => f22 = Some(s.to_string()),
                        _ => {}
                    }
                }
                20 => {
                    let Some((key, val)) = parse_kv_entry_strict(bytes) else {
                        valid = false;
                        break;
                    };
                    if is_known_gen_kv_key(&key) {
                        known_kv_hits += 1;
                    }
                    if key == "last_step_index" {
                        if let Ok(idx) = val.trim().parse::<i64>() {
                            step_indices.push((idx + 1, gen_idx));
                        }
                    }
                }
                _ => {}
            }
        }
        if !valid {
            continue;
        }

        let has_model = f19.is_some() || f21.is_some() || f22.is_some();
        let has_struct = known_kv_hits > 0 || (f19.is_some() && (f21.is_some() || f22.is_some()));
        if !has_model || !has_struct {
            continue;
        }

        let score = (if f19.is_some() { 1000 } else { 0 })
            + (if f21.is_some() || f22.is_some() { 100 } else { 0 })
            + known_kv_hits * 10
            + step_indices.len() * 5;
        let parsed = finalize_gen_metadata(f19, f21, f22, step_indices);
        if best.as_ref().map_or(true, |(best_score, _)| score >= *best_score) {
            best = Some((score, parsed));
        }
    }

    best.map(|(_, parsed)| parsed)
}

pub fn parse_step_metadata(data: &[u8]) -> ParsedStepMetadata {
    let mut step = ParsedStepMetadata::default();
    for (field, value) in iter_fields(data) {
        if let WireValue::Bytes(bytes) = value {
            match field {
                1 => step.began_ms = parse_timestamp_ms(bytes),
                6 => step.first_ms = parse_timestamp_ms(bytes),
                7 => step.ended_ms = parse_timestamp_ms(bytes),
                9 => {
                    for (ufield, uval) in iter_fields(bytes) {
                        match (ufield, uval) {
                            (2, WireValue::Varint(v)) => step.uncached_input = (v as i64).max(0),
                            (3, WireValue::Varint(v)) => step.output = (v as i64).max(0),
                            (4, WireValue::Varint(v)) => step.cache_write = (v as i64).max(0),
                            (5, WireValue::Varint(v)) => step.cache_read = (v as i64).max(0),
                            (11, WireValue::Bytes(s)) => {
                                if let Ok(text) = std::str::from_utf8(s) {
                                    step.response_id = text.trim().to_string();
                                }
                            }
                            _ => {}
                        }
                    }
                }
                20 => {
                    for (gfield, gval) in iter_fields(bytes) {
                        if gfield == 3 {
                            if let WireValue::Varint(v) = gval {
                                step.gen_idx = Some(v as i64);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    step
}

pub fn decode_workspace_uri(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with('[') {
        if let Ok(arr) = serde_json::from_str::<Vec<String>>(trimmed) {
            if let Some(first) = arr.into_iter().find(|s| !s.trim().is_empty()) {
                return first.trim().to_string();
            }
        }
    }
    if trimmed.starts_with("file://") || trimmed.starts_with('/') || trimmed.contains(":\\") {
        return trimmed.to_string();
    }
    if let Some(pos) = trimmed.find("file://") {
        let tail = &trimmed[pos..];
        let end = tail
            .find(|c: char| c.is_control() || c == '"')
            .unwrap_or(tail.len());
        return tail[..end].trim().to_string();
    }
    trimmed.to_string()
}

fn decode_b64_flexible(raw: &str) -> Option<Vec<u8>> {
    let cleaned: String = raw.chars().filter(|ch| !ch.is_ascii_whitespace()).collect();
    if cleaned.is_empty() {
        return None;
    }
    base64::engine::general_purpose::STANDARD
        .decode(&cleaned)
        .or_else(|_| {
            let unpadded = cleaned.trim_end_matches('=');
            base64::engine::general_purpose::STANDARD_NO_PAD.decode(unpadded)
        })
        .or_else(|_| {
            let unpadded = cleaned.trim_end_matches('=');
            base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(unpadded)
        })
        .ok()
}

pub fn is_valid_email(raw: &str) -> bool {
    let trimmed = raw.trim();
    if !(3..=254).contains(&trimmed.len()) {
        return false;
    }
    if trimmed.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return false;
    }
    let Some((local, domain)) = trimmed.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
}

fn email_from_inner_user_pb(bytes: &[u8]) -> Option<String> {
    let fields = iter_fields(bytes);
    for preferred_field in [3u32, 7u32] {
        for (field, value) in &fields {
            if *field == preferred_field {
                if let WireValue::Bytes(raw) = value {
                    if let Ok(text) = std::str::from_utf8(raw) {
                        let candidate = text.trim();
                        if is_valid_email(candidate) {
                            return Some(candidate.to_string());
                        }
                    }
                }
            }
        }
    }
    for (_, value) in fields {
        if let WireValue::Bytes(raw) = value {
            if let Ok(text) = std::str::from_utf8(raw) {
                let candidate = text.trim();
                if is_valid_email(candidate) {
                    return Some(candidate.to_string());
                }
            }
        }
    }
    None
}

fn try_extract_nested_b64_email(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    if is_valid_email(text) {
        return Some(text.to_string());
    }
    let decoded = decode_b64_flexible(text)?;
    email_from_inner_user_pb(&decoded)
}

pub fn extract_user_status_email(raw_b64: &str) -> Option<String> {
    let outer_bytes = decode_b64_flexible(raw_b64)?;
    for (field, value) in iter_fields(&outer_bytes) {
        let WireValue::Bytes(f1_bytes) = value else {
            continue;
        };
        if field == 1 {
            for (sub_field, sub_val) in iter_fields(f1_bytes) {
                let WireValue::Bytes(sub_bytes) = sub_val else {
                    continue;
                };
                if sub_field == 2 {
                    for (_, nested_val) in iter_fields(sub_bytes) {
                        if let WireValue::Bytes(nested_bytes) = nested_val {
                            if let Some(email) = try_extract_nested_b64_email(nested_bytes) {
                                return Some(email);
                            }
                        }
                    }
                    if let Some(email) = try_extract_nested_b64_email(sub_bytes) {
                        return Some(email);
                    }
                } else if sub_field == 1 {
                    if let Some(email) = try_extract_nested_b64_email(sub_bytes) {
                        return Some(email);
                    }
                }
            }
        }
        if let Some(email) = try_extract_nested_b64_email(f1_bytes) {
            return Some(email);
        }
    }
    None
}
