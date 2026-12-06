//! Roo Code 本地与 WSL 任务目录增量扫描器。

use std::collections::{HashMap, HashSet};

use agent2api_collector_sdk::{
    file_name, fs, join_path, parent_path,
    types::{DiscoveredRoot, FileState, FileUpdate, ScanInput, ScanOutput, ScanRecord},
};

use crate::parser::{
    parse_history_item_json, parse_task_history_json, parse_task_metadata_json, parse_ui_messages,
    TaskHistoryMeta, TaskMetadata,
};

const MAX_UI_FILE_BYTES: u64 = 24 * 1024 * 1024;
const MAX_HISTORY_INDEX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_TASK_META_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SMALL_JSON_BYTES: u64 = 512 * 1024;

const BATCH_MAX_PARSED_FILES: usize = 40;
const BATCH_MAX_RECORDS: usize = 1500;

fn read_text_if_within(path: &str, max_bytes: u64) -> Option<String> {
    let stat = fs::stat(path).ok()?;
    if !stat.exists || !stat.is_file || stat.size_bytes <= 0 || stat.size_bytes as u64 > max_bytes {
        return None;
    }
    fs::read_text(path, max_bytes).ok()
}

fn is_dir_exists(path: &str) -> bool {
    fs::stat(path).ok().is_some_and(|s| s.exists && s.is_dir)
}

fn is_file_exists(path: &str) -> bool {
    fs::stat(path).ok().is_some_and(|s| s.exists && s.is_file)
}

fn canonical_seen_key(path: &str) -> String {
    let stripped = path
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .or_else(|| path.strip_prefix(r"\\?\").map(ToString::to_string))
        .unwrap_or_else(|| path.to_string());
    let unified = stripped.replace('\\', "/");
    if unified.starts_with("//") || (unified.len() >= 2 && unified.as_bytes()[1] == b':') {
        unified.to_ascii_lowercase()
    } else {
        unified
    }
}

fn lookup_file_state<'a>(
    states: &'a HashMap<String, FileState>,
    path: &str,
) -> Option<&'a FileState> {
    states.get(path).or_else(|| {
        path.strip_prefix(r"\\?\")
            .and_then(|s| states.get(s))
    })
}

fn load_history_index(storage_root: &str) -> HashMap<String, TaskHistoryMeta> {
    [
        join_path(storage_root, "state/taskHistory.json"),
        join_path(storage_root, "taskHistory.json"),
    ]
    .into_iter()
    .find_map(|p| read_text_if_within(&p, MAX_HISTORY_INDEX_BYTES))
    .map(|t| parse_task_history_json(&t))
    .unwrap_or_default()
}

fn discover_task_ui_files(root: &DiscoveredRoot) -> Vec<(String, String, String)> {
    // 返回 Vec<(storage_root, task_id, ui_messages_path)>
    let mut results = Vec::new();
    let mut task_containers: Vec<(String, String)> = Vec::new();

    let direct_tasks = join_path(&root.path, "tasks");
    if is_dir_exists(&direct_tasks) {
        task_containers.push((root.path.clone(), direct_tasks));
    }

    let data_dir = join_path(&root.path, "data");
    let data_tasks = join_path(&data_dir, "tasks");
    if is_dir_exists(&data_tasks) {
        task_containers.push((data_dir, data_tasks));
    }

    if !task_containers.is_empty() {
        for (storage_root, tasks_dir) in task_containers {
            let Ok(mut entries) = fs::list_dir(&tasks_dir, false, None) else {
                continue;
            };
            entries.sort_by(|a, b| a.path.cmp(&b.path));
            for entry in entries {
                if !entry.is_dir {
                    continue;
                }
                let ui_path = join_path(&entry.path, "ui_messages.json");
                if is_file_exists(&ui_path) {
                    results.push((storage_root.clone(), entry.name, ui_path));
                }
            }
        }
        return results;
    }

    // 兼容用户自定义目录直接填某个单任务目录（包含 ui_messages.json）
    let direct_ui = join_path(&root.path, "ui_messages.json");
    if is_file_exists(&direct_ui) {
        let task_id = file_name(&root.path).to_string();
        results.push((root.path.clone(), task_id, direct_ui));
        return results;
    }

    // 兼容用户自定义目录直接填 tasks/ 目录
    if let Ok(mut entries) = fs::list_dir(&root.path, false, None) {
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        for entry in entries {
            if !entry.is_dir {
                continue;
            }
            let ui_path = join_path(&entry.path, "ui_messages.json");
            if is_file_exists(&ui_path) {
                results.push((root.path.clone(), entry.name, ui_path));
            }
        }
    }

    results
}

fn account_label(root: &DiscoveredRoot) -> String {
    let label = root.kind_label.trim();
    if !label.is_empty() {
        return label.to_string();
    }
    match root.kind.trim() {
        "wsl" => "WSL 目录".to_string(),
        "custom" => "自定义目录".to_string(),
        "cli" => "Roo Code CLI".to_string(),
        _ => "Roo Code".to_string(),
    }
}

fn merge_history_meta(
    per_task: Option<TaskHistoryMeta>,
    index: Option<&TaskHistoryMeta>,
) -> Option<TaskHistoryMeta> {
    match (per_task, index) {
        (Some(mut a), Some(b)) => {
            if a.title.is_empty() {
                a.title = b.title.clone();
            }
            if a.workspace.is_empty() {
                a.workspace = b.workspace.clone();
            }
            if a.model_id.is_empty() {
                a.model_id = b.model_id.clone();
            }
            if a.provider_id.is_empty() {
                a.provider_id = b.provider_id.clone();
            }
            if a.api_protocol.is_empty() {
                a.api_protocol = b.api_protocol.clone();
            }
            Some(a)
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b.clone()),
        (None, None) => None,
    }
}

fn scan_task_file(
    root: &DiscoveredRoot,
    task_id: &str,
    ui_path: &str,
    index_meta: Option<&TaskHistoryMeta>,
    prev_state: Option<&FileState>,
    force_rescan: bool,
    now_ms: i64,
) -> (Vec<ScanRecord>, Option<FileUpdate>) {
    let Ok(stat) = fs::stat(ui_path) else {
        return (Vec::new(), None);
    };
    if !stat.exists || !stat.is_file || stat.size_bytes <= 0 {
        return (Vec::new(), None);
    }
    if !force_rescan {
        if let Some(prev) = prev_state {
            if prev.mtime_ms == stat.mtime_ms && prev.size_bytes == stat.size_bytes {
                return (Vec::new(), None);
            }
        }
    }
    if stat.size_bytes as u64 > MAX_UI_FILE_BYTES {
        return (Vec::new(), None);
    }
    let Ok(ui_text) = fs::read_text(ui_path, MAX_UI_FILE_BYTES) else {
        return (Vec::new(), None);
    };

    let task_dir = parent_path(ui_path).unwrap_or_default();
    let task_meta = if !task_dir.is_empty() {
        read_text_if_within(&join_path(&task_dir, "task_metadata.json"), MAX_TASK_META_BYTES)
            .map(|t| parse_task_metadata_json(&t))
            .unwrap_or_default()
    } else {
        TaskMetadata::default()
    };

    let per_task_history = if !task_dir.is_empty() {
        read_text_if_within(&join_path(&task_dir, "history_item.json"), MAX_SMALL_JSON_BYTES)
            .and_then(|t| parse_history_item_json(&t))
    } else {
        None
    };

    let merged_history = merge_history_meta(per_task_history, index_meta);
    let parsed = parse_ui_messages(&ui_text, &task_meta, merged_history.as_ref(), now_ms);

    let last_done = if force_rescan {
        -1
    } else {
        prev_state.map(|s| s.last_step_idx).unwrap_or(-1)
    };

    let kind_slug = if root.kind.trim().is_empty() {
        "vscode"
    } else {
        root.kind.trim()
    };
    let acc_name = account_label(root);

    let mut new_last = last_done;
    let mut items = Vec::new();
    let mut seen_ts: HashMap<i64, usize> = HashMap::new();

    for turn in parsed.turns {
        let dup_idx = seen_ts.entry(turn.ts).or_insert(0);
        *dup_idx += 1;
        let same_ms_count = *dup_idx;

        if !force_rescan && last_done >= 0 && turn.step_index <= last_done {
            continue;
        }
        if turn.step_index > new_last {
            new_last = turn.step_index;
        }

        let source_key = if same_ms_count == 1 {
            format!("roo-code:{kind_slug}:{task_id}:t:{}", turn.ts)
        } else {
            format!(
                "roo-code:{kind_slug}:{task_id}:t:{}:o:{}",
                turn.ts, turn.turn_ord
            )
        };

        items.push(ScanRecord {
            source_key,
            request_id: String::new(),
            provider: turn.provider.clone(),
            client: "Roo Code".to_string(),
            root_kind: root.kind.clone(),
            account_id: format!("local-direct:{}:{kind_slug}", turn.provider),
            account_name: acc_name.clone(),
            account_email_hint: None,
            model: turn.model.clone(),
            client_model: turn.model,
            reasoning: String::new(),
            protocol: turn.protocol,
            ts: turn.ts,
            duration_ms: turn.duration_ms,
            first_response_ms: None,
            prompt_tokens: turn.prompt_tokens,
            completion_tokens: turn.completion_tokens,
            cache_read_tokens: turn.cache_read_tokens,
            cache_creation_tokens: turn.cache_creation_tokens,
            conversation_id: task_id.to_string(),
            conversation_title: parsed.title.clone(),
            workspace_uri: parsed.workspace.clone(),
            db_path: String::new(),
            transcript_path: ui_path.to_string(),
            step_index: turn.step_index,
            response_id: format!("turn:{}", turn.turn_ord),
        });
    }

    (
        items,
        Some(FileUpdate {
            file_path: ui_path.to_string(),
            mtime_ms: stat.mtime_ms,
            size_bytes: stat.size_bytes,
            last_step_idx: new_last,
        }),
    )
}

pub fn scan(input: ScanInput) -> ScanOutput {
    let mut output = ScanOutput::default();
    let mut parsed_files = 0usize;
    let now_ms = if input.now_ms > 0 {
        input.now_ms
    } else {
        agent2api_collector_sdk::now_ms()
    };

    let mut seen_files: HashSet<String> = HashSet::new();
    let mut history_cache: HashMap<String, HashMap<String, TaskHistoryMeta>> = HashMap::new();

    for root in input.roots.into_iter().filter(|r| r.exists) {
        let task_files = discover_task_ui_files(&root);
        for (storage_root, task_id, ui_path) in task_files {
            if !seen_files.insert(canonical_seen_key(&ui_path)) {
                continue;
            }
            let prev = lookup_file_state(&input.file_states, &ui_path);
            if !input.force_rescan {
                if let (Some(p), Ok(st)) = (prev, fs::stat(&ui_path)) {
                    if p.mtime_ms == st.mtime_ms && p.size_bytes == st.size_bytes {
                        continue;
                    }
                }
            }
            if !output.file_updates.is_empty()
                && (parsed_files >= BATCH_MAX_PARSED_FILES
                    || output.items.len() >= BATCH_MAX_RECORDS)
            {
                output.has_more = true;
                return output;
            }

            let cache_key = canonical_seen_key(&storage_root);
            let history_map = history_cache
                .entry(cache_key)
                .or_insert_with(|| load_history_index(&storage_root));

            let (mut items, upd) = scan_task_file(
                &root,
                &task_id,
                &ui_path,
                history_map.get(&task_id),
                prev,
                input.force_rescan,
                now_ms,
            );
            output.items.append(&mut items);
            if let Some(u) = upd {
                parsed_files += 1;
                output.file_updates.push(u);
            }
        }
    }

    output
}
