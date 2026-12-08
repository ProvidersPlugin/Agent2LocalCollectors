//! Antigravity 当前登录账号邮箱的只读探测（仅读非密文展示字段，不触碰令牌本体）。
//!
//! 同时兼容：
//! - Antigravity 2.x 桌面端：`{app_config}/Antigravity/app_storage.json`
//! - Antigravity 1.x（VS Code 分支）：`{app_config}/Antigravity/User/globalStorage/state.vscdb`
//! - CLI / OAuth 令牌文件：`{root}/antigravity-oauth-token`（仅解 `id_token` 的邮箱声明）
//!
//! 当新旧两套客户端目录共存时，按文件最后修改时间取最新状态；若新版 `app_storage.json`
//! 明显更新于旧版 `state.vscdb`，则直接忽略过期的 `state.vscdb`，避免切号后仍反复归到旧号。

use agent2api_collector_sdk::{fs, join_path, join_segments, sqlite, types::DiscoveredRoot};
use base64::Engine;
use serde_json::{json, Value};

use crate::protobuf::{extract_user_status_email, is_valid_email};

const MAX_OAUTH_TOKEN_BYTES: i64 = 64 * 1024;
const MAX_APP_STORAGE_BYTES: i64 = 16 * 1024 * 1024;
const STALE_VSCDB_GRACE_MS: i64 = 60 * 1000;

const PRIO_OAUTH_TOKEN: u8 = 0;
const PRIO_VSCDB: u8 = 1;
const PRIO_APP_STORAGE: u8 = 2;

pub fn fallback_account_label(kind: &str) -> &'static str {
    match kind {
        "desktop" => "桌面版",
        "insiders" => "Insiders",
        "cli" => "CLI (agy)",
        "t3_acp" => "T3 Code ACP",
        "orca_acp" => "Orca Antigravity",
        "wsl" => "WSL 目录",
        _ => "本机直连",
    }
}

fn aux_kind_for_root(kind: &str, path: &str) -> Option<&'static str> {
    match kind {
        "desktop" => Some("account_state_desktop"),
        "insiders" => Some("account_state_insiders"),
        "custom" | "wsl" => {
            let lower = path.to_ascii_lowercase();
            if lower.contains("cli")
                || lower.contains("agy-sessions")
                || lower.contains("antigravity-acp")
            {
                None
            } else if lower.contains("insiders") {
                Some("account_state_insiders")
            } else {
                Some("account_state_desktop")
            }
        }
        _ => None,
    }
}

pub fn detect_root_email(root: &DiscoveredRoot, auxiliary_roots: &[DiscoveredRoot]) -> Option<String> {
    let mut candidates: Vec<(i64, u8, String)> = Vec::new();

    let token_file = join_path(&root.path, "antigravity-oauth-token");
    if let Some((mtime_ms, email)) = read_email_from_oauth_token_file(&token_file) {
        candidates.push((mtime_ms, PRIO_OAUTH_TOKEN, email));
    }

    let wanted_kind = aux_kind_for_root(&root.kind, &root.path);

    if let Some(wanted_kind) = wanted_kind {
        let matched_aux = select_matching_aux_roots(root, auxiliary_roots, wanted_kind);

        // 先探测新版 `app_storage.json`，记录最新修改时间以便过滤已停更的旧版 1.x `state.vscdb`。
        let mut newest_app_storage_mtime: Option<i64> = None;
        for aux in &matched_aux {
            let storage_path = join_path(&aux.path, "app_storage.json");
            let Ok(stat) = fs::stat(&storage_path) else {
                continue;
            };
            if !stat.exists || !stat.is_file || stat.size_bytes <= 0 {
                continue;
            }
            newest_app_storage_mtime = Some(match newest_app_storage_mtime {
                Some(prev) => prev.max(stat.mtime_ms),
                None => stat.mtime_ms,
            });
            if stat.size_bytes > MAX_APP_STORAGE_BYTES {
                continue;
            }
            if let Ok(text) = fs::read_text(&storage_path, MAX_APP_STORAGE_BYTES as u64) {
                if let Some(email) = extract_email_from_app_storage_json(&text) {
                    candidates.push((stat.mtime_ms, PRIO_APP_STORAGE, email));
                }
            }
        }

        // 再按需探测旧版 `state.vscdb`（兼容根目录与 `User/globalStorage` 两种辅助目录形态）。
        for aux in &matched_aux {
            let vscdb_candidates = [
                join_segments(&aux.path, &["User", "globalStorage", "state.vscdb"]),
                join_path(&aux.path, "state.vscdb"),
            ];
            for db_path in vscdb_candidates {
                let Ok(stat) = fs::stat(&db_path) else {
                    continue;
                };
                if !stat.exists || !stat.is_file {
                    continue;
                }
                let vscdb_mtime = stat.fingerprint_mtime_ms.max(stat.mtime_ms);
                if is_vscdb_stale(newest_app_storage_mtime, vscdb_mtime) {
                    continue;
                }
                if let Some(email) = read_email_from_vscdb(&db_path) {
                    candidates.push((vscdb_mtime, PRIO_VSCDB, email));
                }
            }
        }
    }

    pick_freshest_account_email(&candidates)
}

fn select_matching_aux_roots<'a>(
    root: &DiscoveredRoot,
    auxiliary_roots: &'a [DiscoveredRoot],
    wanted_kind: &str,
) -> Vec<&'a DiscoveredRoot> {
    let want_wsl = root.kind == "wsl";
    let matched: Vec<&DiscoveredRoot> = auxiliary_roots
        .iter()
        .filter(|aux| {
            aux.exists
                && aux.kind == wanted_kind
                && (want_wsl == aux.kind_label.starts_with("WSL"))
        })
        .collect();
    if !want_wsl || matched.len() <= 1 {
        return matched;
    }
    let Some(root_home) = wsl_home_prefix(&root.path, "/.gemini/") else {
        return matched;
    };
    let same_home: Vec<&DiscoveredRoot> = matched
        .iter()
        .copied()
        .filter(|aux| {
            wsl_home_prefix(&aux.path, "/.config/").as_deref() == Some(root_home.as_str())
        })
        .collect();
    if same_home.is_empty() {
        matched
    } else {
        same_home
    }
}

fn wsl_home_prefix(path: &str, marker: &str) -> Option<String> {
    let norm = path.replace('\\', "/").to_ascii_lowercase();
    let idx = norm.find(marker)?;
    let prefix = norm[..idx].trim_end_matches('/');
    (!prefix.is_empty()).then(|| prefix.to_string())
}

fn is_vscdb_stale(newest_app_storage_mtime: Option<i64>, vscdb_mtime: i64) -> bool {
    newest_app_storage_mtime
        .is_some_and(|app_mtime| app_mtime > vscdb_mtime.saturating_add(STALE_VSCDB_GRACE_MS))
}

fn pick_freshest_account_email(candidates: &[(i64, u8, String)]) -> Option<String> {
    candidates
        .iter()
        .max_by_key(|(mtime_ms, prio, _)| (*mtime_ms, *prio))
        .map(|(_, _, email)| email.clone())
}

fn read_email_from_oauth_token_file(path: &str) -> Option<(i64, String)> {
    let stat = fs::stat(path).ok()?;
    if !stat.exists || !stat.is_file || stat.size_bytes <= 0 || stat.size_bytes > MAX_OAUTH_TOKEN_BYTES {
        return None;
    }
    let text = fs::read_text(path, MAX_OAUTH_TOKEN_BYTES as u64).ok()?;
    let json: Value = serde_json::from_str(text.trim()).ok()?;
    let id_token = json.get("id_token").and_then(Value::as_str)?;
    let payload_b64 = id_token.split('.').nth(1)?.trim_end_matches('=');
    let payload_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(payload_b64))
        .ok()?;
    let claims: Value = serde_json::from_slice(&payload_bytes).ok()?;
    let email = claims.get("email").and_then(Value::as_str)?.trim();
    is_valid_email(email).then(|| (stat.mtime_ms, email.to_string()))
}

fn extract_auth_status_email(val: &Value) -> Option<String> {
    let email = match val {
        Value::Object(map) => map.get("email").and_then(Value::as_str).map(ToString::to_string),
        Value::String(raw) => serde_json::from_str::<Value>(raw.trim())
            .ok()
            .and_then(|obj| obj.get("email").and_then(Value::as_str).map(ToString::to_string)),
        _ => None,
    }?;
    let trimmed = email.trim();
    is_valid_email(trimmed).then(|| trimmed.to_string())
}

pub(crate) fn extract_email_from_app_storage_json(text: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(text.trim()).ok()?;
    let obj = parsed.as_object()?;
    if let Some(raw_status) = obj
        .get("antigravityUnifiedStateSync.userStatus")
        .and_then(Value::as_str)
    {
        if let Some(email) = extract_user_status_email(raw_status) {
            return Some(email);
        }
    }
    if let Some(auth_status) = obj.get("antigravityAuthStatus") {
        if let Some(email) = extract_auth_status_email(auth_status) {
            return Some(email);
        }
    }
    for key in [
        "agy.onboarding.lastLoginUsername",
        "jetski.onboarding.lastLoginUsername",
    ] {
        if let Some(raw_name) = obj.get(key).and_then(Value::as_str) {
            if let Some(email) = normalize_plain_username(raw_name) {
                return Some(email);
            }
        }
    }
    None
}

fn query_item_table(db_path: &str, key: &str) -> Option<String> {
    let res = sqlite::query(
        db_path,
        "SELECT value FROM ItemTable WHERE key = ?1 LIMIT 1",
        &[json!(key)],
    )
    .ok()?;
    res.rows.first()?.first().and_then(sqlite::cell_str)
}

fn normalize_plain_username(raw: &str) -> Option<String> {
    let unquoted = raw.trim().trim_matches('"').trim();
    is_valid_email(unquoted).then(|| unquoted.to_string())
}

fn read_email_from_vscdb(db_path: &str) -> Option<String> {
    if let Some(raw_status) = query_item_table(db_path, "antigravityUnifiedStateSync.userStatus") {
        if let Some(email) = extract_user_status_email(&raw_status) {
            return Some(email);
        }
    }
    if let Some(auth_status) = query_item_table(db_path, "antigravityAuthStatus") {
        if let Some(email) = extract_auth_status_email(&Value::String(auth_status)) {
            return Some(email);
        }
    }
    for key in [
        "agy.onboarding.lastLoginUsername",
        "jetski.onboarding.lastLoginUsername",
    ] {
        if let Some(raw_name) = query_item_table(db_path, key) {
            if let Some(email) = normalize_plain_username(&raw_name) {
                return Some(email);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_email_from_app_storage_supports_onboarding_and_auth_keys() {
        let storage = r#"{
            "agy.onboarding.lastLoginUsername": "active@gmail.com",
            "jetski.onboarding.lastLoginUsername": "older@gmail.com"
        }"#;
        assert_eq!(
            extract_email_from_app_storage_json(storage).as_deref(),
            Some("active@gmail.com")
        );

        let quoted = r#"{"jetski.onboarding.lastLoginUsername":"\"quoted@gmail.com\""}"#;
        assert_eq!(
            extract_email_from_app_storage_json(quoted).as_deref(),
            Some("quoted@gmail.com")
        );

        let auth_obj = r#"{
            "antigravityAuthStatus": { "email": "auth@gmail.com" },
            "agy.onboarding.lastLoginUsername": "fallback@gmail.com"
        }"#;
        assert_eq!(
            extract_email_from_app_storage_json(auth_obj).as_deref(),
            Some("auth@gmail.com")
        );
    }

    #[test]
    fn fresher_app_storage_suppresses_stale_vscdb() {
        let app_mtime = 1_795_953_418_000;
        let stale_vscdb = app_mtime - 2 * 24 * 3600 * 1000;
        assert!(is_vscdb_stale(Some(app_mtime), stale_vscdb));
        // 若用户仍在使用 1.x（vscdb 更新于 app_storage），不得误过滤
        assert!(!is_vscdb_stale(Some(stale_vscdb), app_mtime));
        assert!(!is_vscdb_stale(None, stale_vscdb));

        let picked = pick_freshest_account_email(&[
            (stale_vscdb, PRIO_VSCDB, "old@gmail.com".to_string()),
            (app_mtime, PRIO_APP_STORAGE, "new@gmail.com".to_string()),
        ]);
        assert_eq!(picked.as_deref(), Some("new@gmail.com"));

        // 相同时间戳时优先新版 app_storage.json
        let tie = pick_freshest_account_email(&[
            (1000, PRIO_VSCDB, "vscdb@gmail.com".to_string()),
            (1000, PRIO_APP_STORAGE, "app@gmail.com".to_string()),
        ]);
        assert_eq!(tie.as_deref(), Some("app@gmail.com"));
    }

    #[test]
    fn wsl_home_prefix_matches_same_distro_user() {
        let a = wsl_home_prefix(
            r"\\wsl.localhost\Ubuntu\home\alice\.gemini\antigravity",
            "/.gemini/",
        );
        let b = wsl_home_prefix(
            r"\\wsl.localhost\Ubuntu\home\alice\.config\Antigravity",
            "/.config/",
        );
        let c = wsl_home_prefix(
            r"\\wsl.localhost\Debian\home\bob\.config\Antigravity",
            "/.config/",
        );
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn orca_acp_label_and_aux_isolation() {
        assert_eq!(fallback_account_label("orca_acp"), "Orca Antigravity");
        assert_eq!(
            aux_kind_for_root("orca_acp", r"C:\Users\alice\AppData\Roaming\orca\agy-sessions\abc"),
            None
        );
        assert_eq!(
            aux_kind_for_root("custom", r"C:\Users\alice\AppData\Roaming\orca\agy-sessions\abc"),
            None
        );
        assert_eq!(
            aux_kind_for_root("wsl", r"\\wsl.localhost\Ubuntu\home\alice\.orca\agy-sessions\abc"),
            None
        );
        assert_eq!(
            aux_kind_for_root("custom", r"C:\Users\alice\.gemini\antigravity"),
            Some("account_state_desktop")
        );
    }
}
