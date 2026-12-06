//! Kimi CLI / Kimi Code CLI 配置解析（`config.toml`）与模型/协议/提供商推导。

use std::collections::HashMap;

#[derive(Clone, Debug, Default)]
pub struct ModelEntry {
    pub provider: String,
    pub model: String,
}

#[derive(Clone, Debug, Default)]
pub struct KimiConfig {
    pub default_model: String,
    /// provider_id -> provider type (e.g. "kimi", "openai", "openai_responses", "anthropic")
    pub providers: HashMap<String, String>,
    /// config model key -> ModelEntry
    pub models: HashMap<String, ModelEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedModel {
    pub model: String,
    pub client_model: String,
    pub provider: String,
    pub protocol: String,
}

/// 轻量 TOML 解析器：提取 `default_model`、`[providers.<id>].type`、`[models.<key>].{provider,model}`。
pub fn parse_config_toml(raw: &str) -> KimiConfig {
    let mut cfg = KimiConfig::default();
    let mut section = Section::Root;

    enum Section {
        Root,
        Provider(String),
        Model(String),
        Other,
    }

    for raw_line in raw.trim_start_matches('\u{feff}').lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let header = line[1..line.len() - 1].trim();
            if header.starts_with('[') {
                section = Section::Other;
                continue;
            }
            let parts = split_toml_table_path(header);
            section = match parts.as_slice() {
                [p, id] if p == "providers" && !id.is_empty() => Section::Provider(id.clone()),
                [m, key] if m == "models" && !key.is_empty() => Section::Model(key.clone()),
                _ => Section::Other,
            };
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = unquote_toml_token(k.trim());
        let Some(val) = parse_toml_string(v.trim()) else {
            continue;
        };
        if val.is_empty() {
            continue;
        }
        match &section {
            Section::Root => {
                if key == "default_model" {
                    cfg.default_model = val;
                }
            }
            Section::Provider(id) => {
                if key == "type" {
                    cfg.providers.insert(id.clone(), val);
                }
            }
            Section::Model(mkey) => {
                let entry = cfg.models.entry(mkey.clone()).or_default();
                if key == "provider" {
                    entry.provider = val;
                } else if key == "model" {
                    entry.model = val;
                }
            }
            Section::Other => {}
        }
    }
    cfg
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_double && !in_single => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn split_toml_table_path(header: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;

    for ch in header.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '.' if !in_double && !in_single => {
                let seg = cur.trim().to_string();
                if !seg.is_empty() {
                    parts.push(seg);
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let tail = cur.trim().to_string();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn unquote_toml_token(raw: &str) -> String {
    parse_toml_string(raw).unwrap_or_else(|| raw.trim().to_string())
}

fn parse_toml_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => break,
                }
            } else {
                out.push(c);
            }
        }
        return Some(out);
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        return Some(trimmed[1..trimmed.len() - 1].to_string());
    }
    None
}

impl KimiConfig {
    pub fn resolve_model(
        &self,
        raw_model: Option<&str>,
        provider_hint: Option<&str>,
        protocol_hint: Option<&str>,
        fallback_model: &str,
    ) -> ResolvedModel {
        let raw_clean = raw_model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let def = self.default_model.trim();
                if def.is_empty() {
                    None
                } else {
                    Some(def)
                }
            })
            .unwrap_or(fallback_model);

        let mut model = raw_clean.to_string();
        let client_model = raw_clean.to_string();
        let mut prov_key = provider_hint.unwrap_or("").trim().to_string();

        if let Some(entry) = self.models.get(raw_clean) {
            if !entry.model.trim().is_empty() {
                model = entry.model.trim().to_string();
            }
            if prov_key.is_empty() && !entry.provider.trim().is_empty() {
                prov_key = entry.provider.trim().to_string();
            }
        } else if let Some((prefix, rest)) = raw_clean.split_once('/') {
            let prefix_trim = prefix.trim();
            let rest_trim = rest.trim();
            if !rest_trim.is_empty()
                && (self.providers.contains_key(prefix_trim) || is_known_provider_prefix(prefix_trim))
            {
                model = rest_trim.to_string();
                if prov_key.is_empty() {
                    prov_key = prefix_trim.to_string();
                }
            }
        } else if prov_key.is_empty() {
            if let Some(entry) = self.models.values().find(|e| e.model == raw_clean) {
                if !entry.provider.trim().is_empty() {
                    prov_key = entry.provider.trim().to_string();
                }
            }
        }

        let provider_type = self
            .providers
            .get(&prov_key)
            .map(String::as_str)
            .unwrap_or("");

        let protocol = normalize_protocol_hint(protocol_hint.unwrap_or(""))
            .or_else(|| normalize_protocol_hint(provider_type))
            .unwrap_or_else(|| infer_protocol_from_model(&model));

        let provider = infer_provider(&model, &prov_key, provider_type);

        ResolvedModel {
            model,
            client_model,
            provider: provider.to_string(),
            protocol: protocol.to_string(),
        }
    }
}

fn is_known_provider_prefix(prefix: &str) -> bool {
    matches!(
        prefix.to_ascii_lowercase().as_str(),
        "kimi"
            | "kimi-code"
            | "moonshot"
            | "moonshotai"
            | "openai"
            | "anthropic"
            | "deepseek"
            | "google"
            | "gemini"
    )
}

pub fn normalize_protocol_hint(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "kimi" | "openai" | "openai_legacy" | "openai_chat" | "chat" | "chat_completions" => {
            Some("chat_completions")
        }
        "openai_responses" | "responses" => Some("responses"),
        "anthropic" | "messages" | "anthropic_messages" => Some("anthropic"),
        "gemini" | "google" => Some("gemini"),
        _ => None,
    }
}

fn infer_protocol_from_model(model: &str) -> &'static str {
    let lower = model.trim().to_ascii_lowercase();
    if lower.starts_with("claude") {
        "anthropic"
    } else if lower.starts_with("gemini") {
        "gemini"
    } else {
        "chat_completions"
    }
}

fn infer_provider(model: &str, provider_key: &str, provider_type: &str) -> &'static str {
    let m = model.trim().to_ascii_lowercase();
    let pk = provider_key.trim().to_ascii_lowercase();
    let pt = provider_type.trim().to_ascii_lowercase();
    if m.contains("kimi")
        || m.contains("moonshot")
        || pk.contains("kimi")
        || pk.contains("moonshot")
        || pt == "kimi"
    {
        "moonshot"
    } else if m.starts_with("claude") || pk.contains("anthropic") || pt == "anthropic" {
        "anthropic"
    } else if m.starts_with("gpt")
        || m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.contains("codex")
        || pk == "openai"
    {
        "openai"
    } else if m.starts_with("gemini") || pk.contains("gemini") || pk.contains("google") {
        "gemini"
    } else if m.starts_with("deepseek") || pk.contains("deepseek") {
        "deepseek"
    } else {
        "kimi-cli"
    }
}

/// 纯 Rust RFC 1321 MD5（用于把 `kimi.json` 中工作目录路径映射为 `sessions/<md5>` 键，无额外依赖）。
pub fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            m[i] = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let tmp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = tmp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_config_toml_and_resolves_models() {
        let toml = r#"
default_model = "kimi-code/kimi-for-coding" # active default

[providers.kimi-code]
type = "kimi"
base_url = "https://api.kimi.com/coding/v1"

[providers.my-claude]
type = "anthropic"

[models."kimi-code/kimi-for-coding"]
provider = "kimi-code"
model = "kimi-for-coding"

[models."my-claude/claude-sonnet-4"]
provider = "my-claude"
model = "claude-sonnet-4"
"#;
        let cfg = parse_config_toml(toml);
        assert_eq!(cfg.default_model, "kimi-code/kimi-for-coding");

        let def = cfg.resolve_model(None, None, None, "kimi-cli");
        assert_eq!(def.model, "kimi-for-coding");
        assert_eq!(def.client_model, "kimi-code/kimi-for-coding");
        assert_eq!(def.provider, "moonshot");
        assert_eq!(def.protocol, "chat_completions");

        let claude = cfg.resolve_model(Some("my-claude/claude-sonnet-4"), None, None, "kimi-cli");
        assert_eq!(claude.model, "claude-sonnet-4");
        assert_eq!(claude.provider, "anthropic");
        assert_eq!(claude.protocol, "anthropic");
    }

    #[test]
    fn md5_matches_rfc1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
    }
}
