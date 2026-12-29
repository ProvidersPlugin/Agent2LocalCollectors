//! 大体积 `gen_metadata` 的分块安全读取与流式 Protobuf 解析。
//!
//! Antigravity 对话库中最新一条 `gen_metadata.data` 常包含完整上下文与图片，
//! 单行体积可达 20~30+ MiB；经宿主 Base64 JSON 编码后会超过 32 MiB ABI 消息上限。
//! 这里通过 `CASE WHEN LENGTH(data) <= ... THEN data ELSE SUBSTR(data, -...) END`
//! 在 SQLite 侧直接裁切超大行：
//! 1. 常规小行（≤ 128 KiB）按页整块读出，单页上限 64 行（≤ 8 MiB 原始字节），永不超限；
//! 2. 超大行优先从末尾 16 KiB 严格解码字段 19/20/21/22（零额外查询）；
//! 3. 若未来版本把模型字段移出末尾区，则自动退回到基于 `SUBSTR(data, offset, len)` 的
//!    流式 Protobuf 跳过器，按 1 MiB 窗口分块跳过大负载、精准提取模型与思考等级。

use agent2api_collector_sdk::sqlite;
use serde_json::json;

use crate::protobuf::{
    decode_varint, finalize_gen_metadata, parse_gen_metadata, parse_gen_metadata_tail,
    parse_kv_entry, ParsedGenMetadata,
};

const GEN_META_PAGE_ROWS: usize = 64;
const GEN_META_INLINE_MAX_BYTES: i64 = 128 * 1024;
const GEN_META_TAIL_BYTES: i64 = 16 * 1024;
const MAX_GEN_META_PAGES: usize = 2000;
const STREAM_CHUNK_BYTES: usize = 1024 * 1024;
const MAX_METADATA_FIELD_BYTES: usize = 8192;
const MAX_STREAM_FIELDS: usize = 200_000;

fn decode_row(db_path: &str, gen_idx: i64, raw_len: i64, blob: &[u8]) -> ParsedGenMetadata {
    if raw_len <= GEN_META_INLINE_MAX_BYTES {
        return parse_gen_metadata(gen_idx, blob);
    }
    if let Some(parsed) = parse_gen_metadata_tail(gen_idx, blob) {
        return parsed;
    }
    parse_gen_metadata_streaming_sqlite(db_path, gen_idx, raw_len.max(0) as usize)
}

pub(crate) fn load_gen_metadata(db_path: &str) -> Vec<(i64, ParsedGenMetadata)> {
    let mut out = Vec::new();
    let mut last_idx: Option<i64> = None;
    let first_sql = format!(
        "SELECT idx, LENGTH(data), \
         CASE WHEN LENGTH(data) <= {GEN_META_INLINE_MAX_BYTES} THEN data ELSE SUBSTR(data, -{GEN_META_TAIL_BYTES}) END \
         FROM gen_metadata ORDER BY idx ASC LIMIT {GEN_META_PAGE_ROWS}"
    );
    let next_sql = format!(
        "SELECT idx, LENGTH(data), \
         CASE WHEN LENGTH(data) <= {GEN_META_INLINE_MAX_BYTES} THEN data ELSE SUBSTR(data, -{GEN_META_TAIL_BYTES}) END \
         FROM gen_metadata WHERE idx > ?1 ORDER BY idx ASC LIMIT {GEN_META_PAGE_ROWS}"
    );

    for _page in 0..MAX_GEN_META_PAGES {
        let qr = match last_idx {
            None => sqlite::query_ok(db_path, &first_sql, &[]),
            Some(cursor) => sqlite::query_ok(db_path, &next_sql, &[json!(cursor)]),
        };
        let Some(qr) = qr else {
            break;
        };
        let count = qr.rows.len();
        if count == 0 {
            break;
        }
        let mut page_last = None;
        for row in qr.rows {
            let Some(gen_idx) = row.first().and_then(sqlite::cell_i64) else {
                continue;
            };
            page_last = Some(gen_idx);
            let raw_len = row.get(1).and_then(sqlite::cell_i64).unwrap_or(0);
            let Some(blob) = row.get(2).and_then(sqlite::cell_bytes) else {
                continue;
            };
            let parsed = decode_row(db_path, gen_idx, raw_len, &blob);
            out.push((gen_idx, parsed));
        }
        if count < GEN_META_PAGE_ROWS {
            break;
        }
        match page_last {
            Some(next) if last_idx.map_or(true, |prev| next > prev) => last_idx = Some(next),
            _ => break,
        }
    }
    out
}

pub(crate) fn load_latest_gen_metadata(db_path: &str) -> Option<ParsedGenMetadata> {
    let sql = format!(
        "SELECT idx, LENGTH(data), \
         CASE WHEN LENGTH(data) <= {GEN_META_INLINE_MAX_BYTES} THEN data ELSE SUBSTR(data, -{GEN_META_TAIL_BYTES}) END \
         FROM gen_metadata ORDER BY idx DESC LIMIT 4"
    );
    let qr = sqlite::query_ok(db_path, &sql, &[])?;
    for row in qr.rows {
        let Some(gen_idx) = row.first().and_then(sqlite::cell_i64) else {
            continue;
        };
        let raw_len = row.get(1).and_then(sqlite::cell_i64).unwrap_or(0);
        let Some(blob) = row.get(2).and_then(sqlite::cell_bytes) else {
            continue;
        };
        let parsed = decode_row(db_path, gen_idx, raw_len, &blob);
        if parsed.model.is_some() || parsed.reasoning.is_some() {
            return Some(parsed);
        }
    }
    None
}

fn parse_gen_metadata_streaming_sqlite(
    db_path: &str,
    gen_idx: i64,
    total_len: usize,
) -> ParsedGenMetadata {
    parse_gen_metadata_streaming_with(gen_idx, total_len, STREAM_CHUNK_BYTES, |offset, len| {
        let start_1based = i64::try_from(offset).ok()?.checked_add(1)?;
        let len_i64 = i64::try_from(len).ok()?;
        let qr = sqlite::query_ok(
            db_path,
            "SELECT SUBSTR(data, ?1, ?2) FROM gen_metadata WHERE idx = ?3 LIMIT 1",
            &[json!(start_1based), json!(len_i64), json!(gen_idx)],
        )?;
        qr.rows.first()?.first().and_then(sqlite::cell_bytes)
    })
}

struct BlobCursor<F> {
    offset: usize,
    total_len: usize,
    chunk_size: usize,
    buf_start: usize,
    buf: Vec<u8>,
    read_chunk: F,
}

impl<F> BlobCursor<F>
where
    F: FnMut(usize, usize) -> Option<Vec<u8>>,
{
    fn new(total_len: usize, chunk_size: usize, read_chunk: F) -> Self {
        Self {
            offset: 0,
            total_len,
            chunk_size: chunk_size.max(64),
            buf_start: 0,
            buf: Vec::new(),
            read_chunk,
        }
    }

    fn seek(&mut self, pos: usize) {
        self.offset = pos.min(self.total_len);
    }

    fn ensure(&mut self, need: usize, limit: usize) -> bool {
        if need == 0 {
            return true;
        }
        let end = match self.offset.checked_add(need) {
            Some(v) if v <= limit && v <= self.total_len => v,
            _ => return false,
        };
        if self.offset >= self.buf_start && end <= self.buf_start.saturating_add(self.buf.len()) {
            return true;
        }
        let available = self.total_len.saturating_sub(self.offset);
        let fetch_len = self.chunk_size.max(need).min(available);
        let Some(chunk) = (self.read_chunk)(self.offset, fetch_len) else {
            return false;
        };
        if chunk.len() < need {
            return false;
        }
        self.buf_start = self.offset;
        self.buf = chunk;
        true
    }

    fn read_varint(&mut self, limit: usize) -> Option<u64> {
        let avail = limit.saturating_sub(self.offset).min(10);
        if avail == 0 || !self.ensure(1, limit) {
            return None;
        }
        let rel = self.offset - self.buf_start;
        let slice_end = (rel + avail).min(self.buf.len());
        if let Some((val, consumed)) = decode_varint(&self.buf[rel..slice_end]) {
            self.offset += consumed;
            return Some(val);
        }
        if !self.ensure(avail, limit) {
            return None;
        }
        let rel = self.offset - self.buf_start;
        let (val, consumed) = decode_varint(&self.buf[rel..rel + avail])?;
        self.offset += consumed;
        Some(val)
    }

    fn skip(&mut self, n: usize, limit: usize) -> bool {
        match self.offset.checked_add(n) {
            Some(next) if next <= limit && next <= self.total_len => {
                self.offset = next;
                true
            }
            _ => false,
        }
    }

    fn read_bytes(&mut self, n: usize, limit: usize) -> Option<Vec<u8>> {
        if n == 0 {
            return Some(Vec::new());
        }
        if !self.ensure(n, limit) {
            return None;
        }
        let rel = self.offset - self.buf_start;
        let out = self.buf[rel..rel + n].to_vec();
        self.offset += n;
        Some(out)
    }
}

#[derive(Default)]
struct ExtractedMetaFields {
    f19: Option<String>,
    f21: Option<String>,
    f22: Option<String>,
    step_indices: Vec<(i64, i64)>,
}

fn record_meta_field(
    out: &mut ExtractedMetaFields,
    gen_idx: i64,
    field_num: u32,
    bytes: &[u8],
) {
    match field_num {
        19 | 21 | 22 => {
            if let Ok(text) = std::str::from_utf8(bytes) {
                let s = text.trim();
                if !s.is_empty() {
                    match field_num {
                        19 => out.f19 = Some(s.to_string()),
                        21 => out.f21 = Some(s.to_string()),
                        22 => out.f22 = Some(s.to_string()),
                        _ => {}
                    }
                }
            }
        }
        20 => {
            if let Some((key, val)) = parse_kv_entry(bytes) {
                if key == "last_step_index" {
                    if let Ok(idx) = val.trim().parse::<i64>() {
                        out.step_indices.push((idx + 1, gen_idx));
                    }
                }
            }
        }
        _ => {}
    }
}

fn scan_message_range<F>(
    cursor: &mut BlobCursor<F>,
    start: usize,
    end: usize,
    gen_idx: i64,
    collect_inner_f1: bool,
    inner_ranges: &mut Vec<(usize, usize)>,
    extracted: &mut ExtractedMetaFields,
) where
    F: FnMut(usize, usize) -> Option<Vec<u8>>,
{
    cursor.seek(start);
    for _ in 0..MAX_STREAM_FIELDS {
        if cursor.offset >= end {
            break;
        }
        let Some(tag) = cursor.read_varint(end) else {
            break;
        };
        let wire_type = (tag & 0x07) as u8;
        let field_num = (tag >> 3) as u32;
        if field_num == 0 {
            break;
        }
        match wire_type {
            0 => {
                if cursor.read_varint(end).is_none() {
                    break;
                }
            }
            1 => {
                if !cursor.skip(8, end) {
                    break;
                }
            }
            2 => {
                let Some(len_u64) = cursor.read_varint(end) else {
                    break;
                };
                let Ok(len) = usize::try_from(len_u64) else {
                    break;
                };
                if collect_inner_f1 && field_num == 1 {
                    let payload_start = cursor.offset;
                    if !cursor.skip(len, end) {
                        break;
                    }
                    inner_ranges.push((payload_start, payload_start + len));
                } else if matches!(field_num, 19 | 20 | 21 | 22) && len <= MAX_METADATA_FIELD_BYTES
                {
                    let Some(bytes) = cursor.read_bytes(len, end) else {
                        break;
                    };
                    record_meta_field(extracted, gen_idx, field_num, &bytes);
                } else if !cursor.skip(len, end) {
                    break;
                }
            }
            5 => {
                if !cursor.skip(4, end) {
                    break;
                }
            }
            _ => break,
        }
    }
}

pub(crate) fn parse_gen_metadata_streaming_with<F>(
    gen_idx: i64,
    total_len: usize,
    chunk_size: usize,
    read_chunk: F,
) -> ParsedGenMetadata
where
    F: FnMut(usize, usize) -> Option<Vec<u8>>,
{
    if total_len == 0 {
        return ParsedGenMetadata::default();
    }
    let mut cursor = BlobCursor::new(total_len, chunk_size, read_chunk);
    let mut inner_ranges = Vec::new();
    let mut outer_fields = ExtractedMetaFields::default();

    scan_message_range(
        &mut cursor,
        0,
        total_len,
        gen_idx,
        true,
        &mut inner_ranges,
        &mut outer_fields,
    );

    if !inner_ranges.is_empty() {
        let mut inner_fields = ExtractedMetaFields::default();
        let mut unused = Vec::new();
        for (start, end) in inner_ranges {
            scan_message_range(
                &mut cursor,
                start,
                end,
                gen_idx,
                false,
                &mut unused,
                &mut inner_fields,
            );
        }
        finalize_gen_metadata(
            inner_fields.f19,
            inner_fields.f21,
            inner_fields.f22,
            inner_fields.step_indices,
        )
    } else {
        finalize_gen_metadata(
            outer_fields.f19,
            outer_fields.f21,
            outer_fields.f22,
            outer_fields.step_indices,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_varint(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn push_bytes_field(out: &mut Vec<u8>, field: u32, payload: &[u8]) {
        push_varint(out, ((field as u64) << 3) | 2);
        push_varint(out, payload.len() as u64);
        out.extend_from_slice(payload);
    }

    fn encode_kv(key: &str, val: &str) -> Vec<u8> {
        let mut kv = Vec::new();
        push_bytes_field(&mut kv, 1, key.as_bytes());
        push_bytes_field(&mut kv, 2, val.as_bytes());
        kv
    }

    #[test]
    fn tail_parser_extracts_model_from_huge_blob_with_false_tag_noise() {
        let mut inner = Vec::new();
        // 模拟 200 KiB 聊天上下文，并故意塞入容易误判的字段标签字节序列
        let mut big_msg = vec![b'A'; 200 * 1024];
        big_msg.extend_from_slice(&[0x9a, 0x01, 0x05, b'n', b'o', b'i', b's', b'e']);
        big_msg.extend_from_slice(&[0xa2, 0x01, 0x04, 0xff, 0xfe, 0x00, 0x01]);
        big_msg.extend_from_slice(&[0xb2, 0x01, 0x06, 0x18, 0x17, b'b', b'a', b'd', 0x01]);
        push_bytes_field(&mut inner, 2, &big_msg);
        push_bytes_field(&mut inner, 19, b"gemini-4-neon");
        push_bytes_field(&mut inner, 20, &encode_kv("last_step_index", "449"));
        push_bytes_field(&mut inner, 20, &encode_kv("cascade_id", "conv-123"));
        push_bytes_field(&mut inner, 21, b"Gemini 4 Neon (XHigh)");

        let mut outer = Vec::new();
        push_bytes_field(&mut outer, 4, b"header");
        push_bytes_field(&mut outer, 1, &inner);

        let tail = &outer[outer.len() - 16 * 1024..];
        let parsed = parse_gen_metadata_tail(125, tail).expect("tail should parse cleanly");
        assert_eq!(parsed.model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(parsed.reasoning.as_deref(), Some("xhigh"));
        assert_eq!(parsed.step_indices, vec![(450, 125)]);
    }

    #[test]
    fn streaming_parser_skips_huge_fields_even_when_model_is_not_at_tail() {
        let mut inner = Vec::new();
        // 前置超大字段 f2（256 KiB）
        push_bytes_field(&mut inner, 2, &vec![b'X'; 256 * 1024]);
        push_bytes_field(&mut inner, 19, b"gemini-4-neon");
        push_bytes_field(&mut inner, 20, &encode_kv("last_step_index", "446"));
        push_bytes_field(&mut inner, 21, b"Gemini 4 Neon (XHigh)");
        // 后置超大字段 f30（128 KiB），迫使末尾 16 KiB 快速路径失效，走流式分块兜底
        push_bytes_field(&mut inner, 30, &vec![b'Z'; 128 * 1024]);

        let mut outer = Vec::new();
        push_bytes_field(&mut outer, 8, b"small-header");
        push_bytes_field(&mut outer, 1, &inner);

        let tail = &outer[outer.len() - 16 * 1024..];
        assert!(parse_gen_metadata_tail(124, tail).is_none());

        let mut total_bytes_read = 0usize;
        let parsed = parse_gen_metadata_streaming_with(124, outer.len(), 4096, |offset, len| {
            let end = (offset + len).min(outer.len());
            total_bytes_read += end.saturating_sub(offset);
            Some(outer[offset..end].to_vec())
        });
        assert_eq!(parsed.model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(parsed.reasoning.as_deref(), Some("xhigh"));
        assert_eq!(parsed.step_indices, vec![(447, 124)]);
        // 确认跳过了 256 KiB + 128 KiB 大字段，实际读取字节远小于整包体积
        assert!(total_bytes_read < 32 * 1024, "total_bytes_read={total_bytes_read}");
    }
}
