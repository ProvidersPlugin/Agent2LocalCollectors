//! Antigravity 历史记录的思考等级补全逻辑。

use std::collections::HashMap;

use agent2api_collector_sdk::{
    fs,
    types::{BackfillInput, BackfillOutput, BackfillUpdate},
};
use serde_json::Value;

use crate::protobuf::{parse_gen_metadata, parse_step_metadata};
use crate::scanner::{
    query_idx_blob_pages, split_transcript_model_and_reasoning, transcript_row_explicit_reasoning,
};

pub fn backfill_reasoning(input: BackfillInput) -> BackfillOutput {
    if input.candidates.is_empty() {
        return BackfillOutput::default();
    }
    let mut resolved: Vec<Option<String>> = vec![None; input.candidates.len()];

    let mut by_db: HashMap<&str, Vec<usize>> = HashMap::new();
    for (idx, item) in input.candidates.iter().enumerate() {
        let p = item.db_path.trim();
        if !p.is_empty() {
            by_db.entry(p).or_default().push(idx);
        }
    }
    for (db_path, indices) in by_db {
        let Some((by_resp, by_step)) = load_db_reasonings(db_path) else {
            continue;
        };
        for idx in indices {
            let item = &input.candidates[idx];
            let hit = (!item.response_id.trim().is_empty())
                .then(|| by_resp.get(item.response_id.trim()))
                .flatten()
                .or_else(|| by_step.get(&item.step_index));
            if let Some(level) = hit.filter(|v| !v.is_empty()) {
                resolved[idx] = Some(level.clone());
            }
        }
    }

    let mut by_tp: HashMap<&str, Vec<usize>> = HashMap::new();
    for (idx, item) in input.candidates.iter().enumerate() {
        if resolved[idx].is_some() {
            continue;
        }
        let p = item.transcript_path.trim();
        if !p.is_empty() {
            by_tp.entry(p).or_default().push(idx);
        }
    }
    for (tp, indices) in by_tp {
        let map = load_transcript_reasonings(tp);
        if map.is_empty() {
            continue;
        }
        for idx in indices {
            if let Some(level) = map.get(&input.candidates[idx].step_index) {
                resolved[idx] = Some(level.clone());
            }
        }
    }

    let mut updates = Vec::new();
    for (idx, item) in input.candidates.iter().enumerate() {
        let level = resolved[idx]
            .take()
            .or_else(|| split_transcript_model_and_reasoning(&item.model).2);
        if let Some(level) = level.filter(|v| !v.is_empty()) {
            updates.push(BackfillUpdate {
                row_id: item.row_id,
                reasoning: level,
            });
        }
    }
    BackfillOutput { updates }
}

fn load_db_reasonings(db_path: &str) -> Option<(HashMap<String, String>, HashMap<i64, String>)> {
    let mut gen_reasonings: HashMap<i64, String> = HashMap::new();
    let mut step_to_gen: HashMap<i64, i64> = HashMap::new();
    if let Some(rows) = query_idx_blob_pages(db_path, "gen_metadata", "data") {
        for (gen_idx, data) in rows {
            let parsed = parse_gen_metadata(gen_idx, &data);
            if parsed.model.is_some() || parsed.reasoning.is_some() {
                gen_reasonings.insert(gen_idx, parsed.reasoning.unwrap_or_default());
            }
            for (step_idx, g_idx) in parsed.step_indices {
                step_to_gen.insert(step_idx, g_idx);
            }
        }
    }
    if gen_reasonings.is_empty() {
        return None;
    }
    let step_rows = query_idx_blob_pages(db_path, "steps", "metadata")?;
    let mut fallback_entries: Vec<(i64, &String)> =
        gen_reasonings.iter().map(|(k, v)| (*k, v)).collect();
    fallback_entries.sort_by_key(|(k, _)| *k);
    let resolve = |gen_idx: i64| -> String {
        if let Some(level) = gen_reasonings.get(&gen_idx) {
            return level.clone();
        }
        if let Some((_, level)) = fallback_entries.iter().rfind(|(idx, _)| *idx <= gen_idx) {
            return (*level).clone();
        }
        fallback_entries
            .last()
            .map(|(_, l)| (*l).clone())
            .unwrap_or_default()
    };

    let mut by_resp = HashMap::new();
    let mut by_step = HashMap::new();
    for (step_idx, data) in step_rows {
        let meta = parse_step_metadata(&data);
        let gen_idx = step_to_gen
            .get(&step_idx)
            .copied()
            .or(meta.gen_idx)
            .unwrap_or(0);
        let level = resolve(gen_idx);
        if level.is_empty() {
            continue;
        }
        by_step.entry(step_idx).or_insert_with(|| level.clone());
        if !meta.response_id.is_empty() {
            by_resp.entry(meta.response_id).or_insert(level);
        }
    }
    Some((by_resp, by_step))
}

fn load_transcript_reasonings(tp: &str) -> HashMap<i64, String> {
    let mut out = HashMap::new();
    let Ok(content) = fs::read_text(tp, 16 * 1024 * 1024) else {
        return out;
    };
    for (line_idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let kind = row.get("type").and_then(Value::as_str).unwrap_or("");
        let source = row.get("source").and_then(Value::as_str).unwrap_or("");
        if !kind.contains("PLANNER_RESPONSE") && source != "assistant" {
            continue;
        }
        let step_index = row
            .get("step_index")
            .and_then(Value::as_i64)
            .unwrap_or((line_idx + 1) as i64);
        let from_model = row
            .get("model")
            .and_then(Value::as_str)
            .and_then(|raw| split_transcript_model_and_reasoning(raw).2);
        if let Some(level) = from_model.or_else(|| transcript_row_explicit_reasoning(&row)) {
            out.entry(step_index).or_insert(level);
        }
    }
    out
}
