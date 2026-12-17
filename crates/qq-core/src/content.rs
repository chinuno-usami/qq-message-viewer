use crate::error::CoreResult;
use crate::key_provider::to_hex;
use crate::model::{attach_forward_cache_with_status, CachedMessage, Segment};
use crate::wire::{parse_fields, Field};

fn first_varint(fields: &[Field], num: u32) -> Option<i64> {
    fields
        .iter()
        .find(|f| f.number == num && f.wire_type == 0)
        .map(|f| f.varint_value as i64)
}
fn first_string(fields: &[Field], num: u32) -> Option<String> {
    fields
        .iter()
        .find(|f| f.number == num && f.wire_type == 2)
        .map(|f| String::from_utf8_lossy(&f.bytes).into_owned())
}
fn string_or(fields: &[Field], num: u32) -> String {
    first_string(fields, num).unwrap_or_default()
}
fn flex_i64(fields: &[Field], num: u32) -> Option<i64> {
    if let Some(v) = first_varint(fields, num) {
        return Some(v);
    }
    first_string(fields, num)?.trim().parse::<i64>().ok()
}
fn flex_string(fields: &[Field], num: u32) -> String {
    if let Some(v) = first_varint(fields, num) {
        return v.to_string();
    }
    string_or(fields, num)
}
fn md5_of(f: &Field) -> String {
    if f.wire_type == 2 && f.bytes.len() == 16 {
        return to_hex(&f.bytes);
    }
    if f.wire_type == 2 {
        if let Ok(s) = std::str::from_utf8(&f.bytes) {
            let t = s.trim().to_lowercase();
            if !t.is_empty() && t.chars().all(|c| c.is_ascii_hexdigit()) {
                return t;
            }
        }
        return to_hex(&f.bytes);
    }
    String::new()
}

fn first_string_any(fields: &[Field], nums: &[u32]) -> String {
    for n in nums {
        if let Some(s) = first_string(fields, *n) {
            if !s.is_empty() {
                return s;
            }
        }
    }
    String::new()
}
fn md5_from_bytes(b: &[u8], depth: usize) -> String {
    if b.len() == 16 {
        return to_hex(b);
    }
    if let Ok(s) = std::str::from_utf8(b) {
        let t = s.trim().to_lowercase();
        if t.len() == 32 && t.chars().all(|c| c.is_ascii_hexdigit()) {
            return t;
        }
    }
    if depth < 3 {
        if let Ok(sub) = parse_fields(b) {
            for f in &sub {
                if f.wire_type == 2 && !f.bytes.is_empty() {
                    if f.bytes.len() == 16 {
                        return to_hex(&f.bytes);
                    }
                    if let Ok(s) = std::str::from_utf8(&f.bytes) {
                        let t = s.trim().to_lowercase();
                        if t.len() == 32 && t.chars().all(|c| c.is_ascii_hexdigit()) {
                            return t;
                        }
                    }
                    let inner = md5_from_bytes(&f.bytes, depth + 1);
                    if !inner.is_empty() {
                        return inner;
                    }
                }
            }
        }
    }
    String::new()
}
fn extract_md5(fields: &[Field], num: u32) -> String {
    if let Some(f) = fields.iter().find(|f| f.number == num && f.wire_type == 2) {
        let m = md5_of(f);
        if m.len() == 32 {
            return m;
        }
        let deep = md5_from_bytes(&f.bytes, 0);
        if !deep.is_empty() {
            return deep;
        }
        return m;
    }
    String::new()
}
fn extract_md5_any(fields: &[Field], nums: &[u32]) -> String {
    for n in nums {
        let m = extract_md5(fields, *n);
        if !m.is_empty() {
            return m;
        }
    }
    String::new()
}

/// 图片段旧数据的 `45503` 兜底：该字段通常是资源 ID / 下载令牌，
/// 仅在内容明确是合法 MD5（32 位 hex 文本，或 16 字节非 UTF-8 二进制）时采用，
/// 避免把 16 字节的可打印资源令牌误判成 MD5。
fn extract_legacy_image_md5_45503(fields: &[Field]) -> String {
    let Some(f) = fields
        .iter()
        .find(|f| f.number == 45503 && f.wire_type == 2)
    else {
        return String::new();
    };
    if let Ok(s) = std::str::from_utf8(&f.bytes) {
        let t = s.trim().to_lowercase();
        if t.len() == 32 && t.chars().all(|c| c.is_ascii_hexdigit()) {
            return t;
        }
        return String::new();
    }
    if f.bytes.len() == 16 {
        return to_hex(&f.bytes);
    }
    String::new()
}
/// 是否含 \t \n \r 以外的 ASCII 控制字符（< 0x20）——这类字节更可能是嵌套 protobuf。
fn has_control_bytes(b: &[u8]) -> bool {
    b.iter()
        .any(|&c| c < 0x20 && !matches!(c, b'\t' | b'\n' | b'\r'))
}
fn string_from_bytes(b: &[u8], depth: usize) -> String {
    let utf8 = std::str::from_utf8(b).ok();
    // 纯文本（无控制字符）直接返回；含控制字符时优先尝试按 protobuf 递归解析
    if let Some(s) = utf8 {
        if !s.is_empty() && !has_control_bytes(b) {
            return s.to_string();
        }
    }
    if depth < 3 {
        if let Ok(sub) = parse_fields(b) {
            for n in [1u32, 2, 3, 4, 5] {
                if let Some(f) = sub.iter().find(|f| f.number == n && f.wire_type == 2) {
                    let v = string_from_bytes(&f.bytes, depth + 1);
                    if !v.is_empty() {
                        return v;
                    }
                }
            }
            for f in &sub {
                if f.wire_type == 2 && !f.bytes.is_empty() {
                    let v = string_from_bytes(&f.bytes, depth + 1);
                    if !v.is_empty() && v.chars().any(|c| c.is_alphanumeric()) {
                        return v;
                    }
                }
            }
        }
    }
    // protobuf 解析无果：合法 UTF-8 且无 NUL 时仍按原文返回（兼容含控制字符的纯文本）
    if let Some(s) = utf8 {
        if !s.contains('\0') && !s.is_empty() {
            return s.to_string();
        }
    }
    String::from_utf8_lossy(b).trim_matches('\0').to_string()
}
fn extract_string(fields: &[Field], num: u32) -> String {
    if let Some(f) = fields.iter().find(|f| f.number == num && f.wire_type == 2) {
        let s = string_from_bytes(&f.bytes, 0);
        if !s.is_empty() {
            return s;
        }
    }
    flex_string(fields, num)
}
fn extract_string_any(fields: &[Field], nums: &[u32]) -> String {
    for n in nums {
        let s = extract_string(fields, *n);
        if !s.is_empty() {
            return s;
        }
    }
    String::new()
}
fn json_value(s: &str, key: &str) -> Option<String> {
    let pat = format!("\"{}\"", key);
    let idx = s.find(&pat)?;
    let rest = &s[idx + pat.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    if !after.starts_with('"') {
        return None;
    }
    let mut out = String::new();
    let mut chars = after[1..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'u' => {
                    let cp = json_hex4(&mut chars)?;
                    if (0xD800..0xDC00).contains(&cp) {
                        // 代理对：期望紧跟 \uDCxx
                        let mut look = chars.clone();
                        if look.next() == Some('\\') && look.next() == Some('u') {
                            if let Some(lo) = json_hex4(&mut look) {
                                if (0xDC00..0xE000).contains(&lo) {
                                    chars = look;
                                    let c = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                    out.push(char::from_u32(c).unwrap_or('\u{FFFD}'));
                                    continue;
                                }
                            }
                        }
                        out.push('\u{FFFD}');
                    } else {
                        out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                    }
                }
                // \" \\ \/ 及其它未知转义：保留转义后的字符本身
                other => out.push(other),
            },
            _ => out.push(c),
        }
    }
    None
}
fn json_hex4(chars: &mut std::str::Chars<'_>) -> Option<u32> {
    let mut v = 0u32;
    for _ in 0..4 {
        v = v * 16 + chars.next()?.to_digit(16)?;
    }
    Some(v)
}
fn xml_to_text(xml: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in xml.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}
fn gray_tip_text(fields: &[Field]) -> String {
    let j = extract_string(fields, 48271);
    if !j.is_empty() {
        for k in ["text", "msg", "content", "title"] {
            if let Some(v) = json_value(&j, k) {
                if !v.is_empty() {
                    return v;
                }
            }
        }
        if !j.starts_with('{') {
            return j;
        }
    }
    let xml = extract_string(fields, 48214);
    if !xml.is_empty() {
        let t = xml_to_text(&xml);
        if !t.is_empty() {
            return t;
        }
    }
    let mut names: Vec<String> = Vec::new();
    for f in fields
        .iter()
        .filter(|f| f.number == 48210 && f.wire_type == 2)
    {
        if let Ok(sub) = parse_fields(&f.bytes) {
            let n = extract_string(&sub, 1006);
            if !n.is_empty() {
                names.push(n);
            }
        }
    }
    let action = first_string_any(fields, &[48211, 48212, 48213]);
    if names.is_empty() {
        if action.is_empty() {
            "戳一戳".to_string()
        } else {
            format!("戳一戳 {}", action)
        }
    } else if action.is_empty() {
        format!("{} 戳一戳", names.join("、"))
    } else {
        format!("{} {} 戳一戳", names.join("、"), action)
    }
}

const MAX_DEPTH: usize = 4;

/// 解析 `[40800]` 消息体。顶层为 repeated field 40800（每个元素是 MsgContent）。
/// 也兼容直接存放单个 MsgContent 的旧数据。任何畸形输入返回 Err，由调用方降级为 Corrupted，不 panic。
pub fn parse_msg_body(blob: &[u8]) -> CoreResult<Vec<Segment>> {
    if blob.is_empty() {
        return Ok(Vec::new());
    }
    let fields = parse_fields(blob)?;
    let mut out = Vec::new();
    let mut saw_wrapper = false;
    for f in &fields {
        if f.number == 40800 && f.wire_type == 2 {
            saw_wrapper = true;
            match parse_fields(&f.bytes) {
                Ok(sub) => {
                    if let Some(seg) = parse_content_fields(&sub, 1) {
                        out.push(seg);
                    } else if !sub.is_empty() {
                        out.push(Segment::Unknown {
                            content_type: -1,
                            raw_len: f.bytes.len(),
                        });
                    }
                }
                Err(_) => out.push(Segment::Unknown {
                    content_type: -1,
                    raw_len: f.bytes.len(),
                }),
            }
        }
    }
    if !saw_wrapper {
        // 兼容：字段直接是 MsgContent
        if let Some(seg) = parse_content_fields(&fields, 0) {
            out.push(seg);
        } else if !fields.is_empty() {
            // 可能是 repeated 内容但字段号不是 40800
            let mut parsed = false;
            for f in &fields {
                if f.wire_type == 2 {
                    if let Ok(sub) = parse_fields(&f.bytes) {
                        if let Some(seg) = parse_content_fields(&sub, 1) {
                            out.push(seg);
                            parsed = true;
                        }
                    }
                }
            }
            if !parsed {
                out.push(Segment::Unknown {
                    content_type: -1,
                    raw_len: blob.len(),
                });
            }
        }
    }
    Ok(out)
}

const MAX_CACHE_DEPTH: usize = 8;
const MAX_CACHE_MESSAGES: usize = 500;

/// 单条消息 `40900` 缓存解析结果。
#[derive(Debug, Clone, Default)]
pub struct ParsedCachedMessages {
    pub messages: Vec<CachedMessage>,
    /// 是否因单条/页面预算或递归深度限制而丢弃了部分缓存内容。
    pub truncated: bool,
}

/// 兼容旧调用：使用单条消息独立预算解析，不暴露截断状态。
pub fn parse_cached_messages(blob: &[u8]) -> Vec<CachedMessage> {
    let mut budget = MAX_CACHE_MESSAGES;
    parse_cached_messages_with_budget(blob, &mut budget).messages
}

/// 解析 `[40900]` 列中的 MsgCache / 转发消息快照，并共享调用方传入的页面级预算。
pub fn parse_cached_messages_with_budget(
    blob: &[u8],
    remaining_budget: &mut usize,
) -> ParsedCachedMessages {
    let mut result = ParsedCachedMessages::default();
    if blob.is_empty() {
        return result;
    }
    let Ok(fields) = parse_fields(blob) else {
        return result;
    };
    let is_direct_message = fields.iter().any(|f| f.number == 40800 && f.wire_type == 2)
        || fields
            .iter()
            .any(|f| matches!(f.number, 40001 | 40011 | 40020 | 40050 | 40093));
    let has_wrapper = fields.iter().any(|f| f.number == 40900 && f.wire_type == 2);
    if !is_direct_message && !has_wrapper {
        return result;
    }
    let cap = (*remaining_budget).min(MAX_CACHE_MESSAGES);
    let mut ctx = CacheParseCtx { budget: cap };
    if is_direct_message {
        result.truncated = parse_cached_fields_into(&fields, 0, &mut ctx, &mut result.messages);
    } else {
        for f in fields
            .iter()
            .filter(|f| f.number == 40900 && f.wire_type == 2)
        {
            result.truncated |= parse_cached_into(&f.bytes, 0, &mut ctx, &mut result.messages);
        }
    }
    let used = cap.saturating_sub(ctx.budget);
    *remaining_budget = remaining_budget.saturating_sub(used);
    result
}

struct CacheParseCtx {
    budget: usize,
}

fn parse_cached_into(
    blob: &[u8],
    depth: usize,
    ctx: &mut CacheParseCtx,
    out: &mut Vec<CachedMessage>,
) -> bool {
    if blob.is_empty() {
        return false;
    }
    if depth > MAX_CACHE_DEPTH {
        return true;
    }
    if ctx.budget == 0 {
        return true;
    }
    let Ok(fields) = parse_fields(blob) else {
        return false;
    };
    parse_cached_fields_into(&fields, depth, ctx, out)
}

fn parse_cached_fields_into(
    fields: &[Field],
    depth: usize,
    ctx: &mut CacheParseCtx,
    out: &mut Vec<CachedMessage>,
) -> bool {
    if depth > MAX_CACHE_DEPTH {
        return true;
    }
    if ctx.budget == 0 {
        return true;
    }
    let has_blob = fields.iter().any(|f| f.number == 40800 && f.wire_type == 2);
    let child_fields: Vec<&Field> = fields
        .iter()
        .filter(|f| f.number == 40900 && f.wire_type == 2)
        .collect();
    // 纯容器（没有 40800 正文、只有子 40900）：透传子消息，避免整棵子树丢失。
    if !has_blob && !child_fields.is_empty() {
        let mut truncated = false;
        for f in child_fields {
            truncated |= parse_cached_into(&f.bytes, depth + 1, ctx, out);
        }
        return truncated;
    }
    let has_scalar = fields
        .iter()
        .any(|f| matches!(f.number, 40001 | 40020 | 40050 | 40093));
    if !has_blob && !has_scalar {
        return false;
    }
    ctx.budget -= 1;
    let mut segments = Vec::new();
    for f in fields
        .iter()
        .filter(|f| f.number == 40800 && f.wire_type == 2)
    {
        segments.extend(parse_content_bytes(&f.bytes, 0));
    }
    let mut children = Vec::new();
    let mut truncated = false;
    for f in child_fields {
        truncated |= parse_cached_into(&f.bytes, depth + 1, ctx, &mut children);
    }
    attach_forward_cache_with_status(&mut segments, children, truncated);
    out.push(CachedMessage {
        msg_id: flex_i64(fields, 40001).unwrap_or(0),
        seq: flex_i64(fields, 40003).unwrap_or(0),
        time: flex_i64(fields, 40050).unwrap_or(0),
        sender_uid: extract_string(fields, 40020),
        sender_qq: flex_i64(fields, 40033).unwrap_or(0),
        sender_name: extract_string(fields, 40093),
        sender_card: extract_string(fields, 40090),
        segments,
    });
    truncated
}

fn parse_content_bytes(bytes: &[u8], depth: usize) -> Vec<Segment> {
    if depth > MAX_DEPTH {
        return vec![Segment::Unknown {
            content_type: -1,
            raw_len: bytes.len(),
        }];
    }
    let Ok(fields) = parse_fields(bytes) else {
        return vec![Segment::Unknown {
            content_type: -1,
            raw_len: bytes.len(),
        }];
    };
    // 若内容本身是 repeated 40800 包装
    if fields.iter().any(|f| f.number == 40800 && f.wire_type == 2)
        && !fields.iter().any(|f| f.number == 45002)
    {
        let mut out = Vec::new();
        for f in fields
            .iter()
            .filter(|f| f.number == 40800 && f.wire_type == 2)
        {
            out.extend(parse_content_bytes(&f.bytes, depth + 1));
        }
        return out;
    }
    match parse_content_fields(&fields, depth) {
        Some(seg) => vec![seg],
        None => vec![Segment::Unknown {
            content_type: -1,
            raw_len: bytes.len(),
        }],
    }
}

/// 解析一个 MsgContent 的字段集合（depth 用于递归嵌套限制）。
fn parse_content_fields(fields: &[Field], depth: usize) -> Option<Segment> {
    if depth > MAX_DEPTH {
        return None;
    }
    let raw_type = first_varint(fields, 45002)?;
    // 超出 i32 的类型值不截断（截断后可能误命中已知类型），直接当 Unknown
    let Ok(content_type) = i32::try_from(raw_type) else {
        return Some(Segment::Unknown {
            content_type: raw_type,
            raw_len: fields.iter().map(|f| f.bytes.len()).sum(),
        });
    };
    let seg = match content_type {
        1 => {
            let text = extract_string(fields, 45101);
            let at_qq = flex_i64(fields, 45103).filter(|v| *v != 0);
            let at_uid = first_string(fields, 45105).filter(|s| !s.is_empty());
            Segment::Text {
                text,
                at_qq,
                at_uid,
            }
        }
        2 => {
            let raw_path = extract_string(fields, 45812);
            let raw_path = crate::media::clean_message_path(&raw_path);
            let raw_local_path = if raw_path.is_empty() {
                None
            } else {
                Some(raw_path)
            };
            Segment::Image {
                // 图片优先取 md5Bytes / 封面 MD5；部分旧版本图片段只在 45503 中存内容 MD5，
                // 仅严格校验通过时作为最后兜底，避免把资源 ID 误当 MD5。
                md5: {
                    let primary = extract_md5_any(fields, &[45406, 45862]);
                    if primary.is_empty() {
                        extract_legacy_image_md5_45503(fields)
                    } else {
                        primary
                    }
                },
                file_name: extract_string_any(fields, &[45402, 45403, 45815]),
                local_path: None,
                raw_local_path,
                size: flex_i64(fields, 45405).unwrap_or(0),
                width: flex_i64(fields, 45411).unwrap_or(0),
                height: flex_i64(fields, 45412).unwrap_or(0),
            }
        }
        3 => {
            let p = extract_string(fields, 45403);
            let name = extract_string(fields, 45402);
            let p = crate::media::clean_message_path(&p);
            let raw_local_path = if p.contains('/') || p.contains('\\') {
                Some(p.clone())
            } else {
                None
            };
            Segment::File {
                name: if !name.is_empty() {
                    name
                } else if !raw_local_path.is_some() {
                    p
                } else {
                    String::new()
                },
                // 45503 是 fileToken（下载凭据），不是文件 MD5；只使用 45406 md5Bytes
                md5: extract_md5(fields, 45406),
                size: flex_i64(fields, 45405).unwrap_or(0),
                local_path: None,
                raw_local_path,
                thumb_path: None,
            }
        }
        4 => {
            let raw_path = extract_string_any(fields, &[45812, 45403]);
            let _ = raw_path;
            let duration_ms = flex_i64(fields, 45906)
                .filter(|v| *v > 0)
                .and_then(|s| s.checked_mul(1000));
            Segment::Voice {
                md5: extract_md5(fields, 45406),
                file_name: extract_string_any(fields, &[45402, 45403]),
                local_path: None,
                duration_ms,
            }
        }
        5 => {
            let raw_path = extract_string_any(fields, &[45812, 45403]);
            let raw_path = crate::media::clean_message_path(&raw_path);
            let raw_local_path = if raw_path.contains('/') || raw_path.contains('\\') {
                Some(raw_path)
            } else {
                None
            };
            // 45503 是资源 ID/fileToken，不是内容 MD5；MD5 只取 45406，封面 MD5 取 45862
            Segment::Video {
                md5: extract_md5_any(fields, &[45406, 45862]),
                thumb_md5: extract_md5_any(fields, &[45862]),
                file_name: extract_string_any(fields, &[45402, 45403]),
                local_path: None,
                thumb_path: None,
                raw_local_path,
                size: flex_i64(fields, 45405).unwrap_or(0),
                width: flex_i64(fields, 45413)
                    .or_else(|| flex_i64(fields, 45411))
                    .unwrap_or(0),
                height: flex_i64(fields, 45414)
                    .or_else(|| flex_i64(fields, 45412))
                    .unwrap_or(0),
                duration: flex_i64(fields, 45415),
            }
        }
        6 => Segment::Face {
            id: flex_i64(fields, 47601).unwrap_or(0),
            text: extract_string_any(fields, &[47602, 47603]),
        },
        7 => {
            let target_msg_id = flex_i64(fields, 47401)
                .or_else(|| flex_i64(fields, 47422))
                .unwrap_or(0);
            let target_seq = flex_i64(fields, 47402).unwrap_or(0);
            // 样本实测 47403 是被引用发送者 UIN，47404 才是被引用时间
            let target_time = flex_i64(fields, 47404)
                .or_else(|| flex_i64(fields, 47403))
                .unwrap_or(0);
            let summary = extract_string(fields, 47413);
            let sender_name = extract_string(fields, 47421);
            let mut inner = Vec::new();
            for f in fields
                .iter()
                .filter(|f| f.number == 47423 && f.wire_type == 2)
            {
                inner.extend(parse_content_bytes(&f.bytes, depth + 1));
            }
            Segment::Reply {
                target_msg_id,
                target_seq,
                target_time,
                summary,
                sender_name,
                inner,
            }
        }
        8 => Segment::GrayTip {
            text: gray_tip_text(fields),
        },
        9 => {
            let summary = extract_string_any(fields, &[48602, 47901, 48701]);
            Segment::RedBag {
                summary: if summary.is_empty() {
                    "红包".into()
                } else {
                    summary
                },
            }
        }
        10 => Segment::Forward {
            json: extract_string(fields, 47901),
            cached: Vec::new(),
            cache_truncated: false,
        },
        11 => Segment::MarketFace {
            pack_id: flex_string(fields, 80810),
            resid: flex_string(fields, 80824),
            name: extract_string_any(fields, &[80900, 80903]),
            width: flex_i64(fields, 80909).unwrap_or(0),
            height: flex_i64(fields, 80910).unwrap_or(0),
        },
        14 => Segment::RichText {
            text: extract_string(fields, 48701),
        },
        16 => Segment::Ark {
            xml: extract_string(fields, 48602),
            name: extract_string_any(fields, &[48603, 48601]),
            cached: Vec::new(),
            cache_truncated: false,
        },
        21 => Segment::Call {
            call_type: flex_i64(fields, 48151).unwrap_or(0),
            duration: flex_i64(fields, 48152).unwrap_or(0),
            summary: extract_string_any(fields, &[48153, 48157]),
        },
        other => Segment::Unknown {
            content_type: other as i64,
            raw_len: fields.iter().map(|f| f.bytes.len()).sum(),
        },
    };
    Some(seg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn varint(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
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
        out
    }
    fn field_varint(num: u32, v: u64) -> Vec<u8> {
        let mut out = varint((num as u64) << 3);
        out.extend(varint(v));
        out
    }
    fn field_bytes(num: u32, data: &[u8]) -> Vec<u8> {
        let mut out = varint(((num as u64) << 3) | 2);
        out.extend(varint(data.len() as u64));
        out.extend_from_slice(data);
        out
    }
    fn content(ct: i32, extra: &[Vec<u8>]) -> Vec<u8> {
        let mut out = field_varint(45002, ct as u64);
        for e in extra {
            out.extend_from_slice(e);
        }
        out
    }
    fn body(contents: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for c in contents {
            out.extend(field_bytes(40800, c));
        }
        out
    }

    #[test]
    fn text_message() {
        let c = content(1, &[field_bytes(45101, "你好".as_bytes())]);
        let segs = parse_msg_body(&body(&[c])).unwrap();
        assert_eq!(segs.len(), 1);
        match &segs[0] {
            Segment::Text { text, .. } => assert_eq!(text, "你好"),
            _ => panic!("expected text"),
        }
    }

    #[test]
    fn multi_segment_reply_and_text() {
        let inner = content(1, &[field_bytes(45101, b"old")]);
        let reply = content(
            7,
            &[
                field_varint(47401, 42),
                field_varint(47402, 7),
                field_varint(47403, 1700000000),
                field_bytes(47413, b"summary"),
                field_bytes(47421, b"Alice"),
                field_bytes(47423, &inner),
            ],
        );
        let text = content(1, &[field_bytes(45101, b"new")]);
        let segs = parse_msg_body(&body(&[reply, text])).unwrap();
        assert_eq!(segs.len(), 2);
        match &segs[0] {
            Segment::Reply {
                target_msg_id,
                target_seq,
                target_time,
                summary,
                sender_name,
                inner,
            } => {
                assert_eq!(*target_msg_id, 42);
                assert_eq!(*target_seq, 7);
                assert_eq!(*target_time, 1700000000);
                assert_eq!(summary, "summary");
                assert_eq!(sender_name, "Alice");
                assert_eq!(inner.len(), 1);
            }
            _ => panic!("expected reply"),
        }
        assert!(matches!(&segs[1], Segment::Text { text, .. } if text == "new"));
    }

    #[test]
    fn image_voice_and_unknown() {
        let img = content(
            2,
            &[
                field_bytes(45402, b"ABC.JPG"),
                field_varint(45405, 1234),
                field_bytes(45406, &[0xab; 16]),
                field_varint(45411, 640),
                field_varint(45412, 480),
            ],
        );
        let voice = content(
            4,
            &[
                field_bytes(45402, b"a.amr"),
                field_bytes(45406, &[0xcd; 16]),
            ],
        );
        let unknown = content(99, &[field_bytes(99999, b"xyz")]);
        let segs = parse_msg_body(&body(&[img, voice, unknown])).unwrap();
        match &segs[0] {
            Segment::Image {
                md5,
                file_name,
                width,
                height,
                size,
                ..
            } => {
                assert_eq!(md5, &"ab".repeat(16));
                assert_eq!(file_name, "ABC.JPG");
                assert_eq!(*width, 640);
                assert_eq!(*height, 480);
                assert_eq!(*size, 1234);
            }
            _ => panic!("expected image"),
        }
        assert!(matches!(&segs[1], Segment::Voice { md5, .. } if md5 == &"cd".repeat(16)));
        assert!(matches!(
            &segs[2],
            Segment::Unknown {
                content_type: 99,
                ..
            }
        ));
    }

    #[test]
    fn file_path_strips_ntosfull_prefix_and_ignores_file_token() {
        let file = content(
            3,
            &[
                field_bytes(45402, b"report.pdf"),
                field_bytes(
                    45403,
                    b"::NTOSFull::C:\\Users\\x\\nt_qq\\nt_data\\FileRecv\\report.pdf",
                ),
                field_varint(45405, 2048),
                field_bytes(45406, &[0xab; 16]),
                field_bytes(45503, b"not-an-md5-token"),
            ],
        );
        let segs = parse_msg_body(&body(&[file])).unwrap();
        match &segs[0] {
            Segment::File {
                name,
                md5,
                raw_local_path,
                ..
            } => {
                assert_eq!(name, "report.pdf");
                assert_eq!(md5, &"ab".repeat(16));
                assert_eq!(
                    raw_local_path.as_deref(),
                    Some(r"C:\Users\x\nt_qq\nt_data\FileRecv\report.pdf")
                );
            }
            _ => panic!("expected file"),
        }
    }

    #[test]
    fn resource_id_45503_is_not_treated_as_md5() {
        let image = content(
            2,
            &[
                field_bytes(45402, b"a.jpg"),
                field_bytes(45503, b"not-an-md5-token"),
            ],
        );
        let file = content(
            3,
            &[
                field_bytes(45402, b"a.pdf"),
                field_bytes(45503, b"not-an-md5-token"),
            ],
        );
        let voice = content(
            4,
            &[
                field_bytes(45402, b"a.amr"),
                field_bytes(45503, b"not-an-md5-token"),
            ],
        );
        let video = content(
            5,
            &[
                field_bytes(45402, b"a.mp4"),
                field_bytes(45503, b"not-an-md5-token"),
            ],
        );
        let segs = parse_msg_body(&body(&[image, file, voice, video])).unwrap();
        assert!(matches!(&segs[0], Segment::Image { md5, .. } if md5.is_empty()));
        assert!(matches!(&segs[1], Segment::File { md5, .. } if md5.is_empty()));
        assert!(matches!(&segs[2], Segment::Voice { md5, .. } if md5.is_empty()));
        assert!(matches!(&segs[3], Segment::Video { md5, .. } if md5.is_empty()));
    }

    #[test]
    fn legacy_image_md5_45503_is_used_only_as_fallback() {
        let legacy_md5 = "cd".repeat(16);
        let binary_md5 = [0xffu8; 16];
        let image = content(
            2,
            &[
                field_bytes(45402, b"anim.gif"),
                field_bytes(45503, legacy_md5.as_bytes()),
            ],
        );
        let image_with_primary = content(
            2,
            &[
                field_bytes(45402, b"anim.gif"),
                field_bytes(45406, &[0xab; 16]),
                field_bytes(45503, legacy_md5.as_bytes()),
            ],
        );
        let image_binary = content(
            2,
            &[
                field_bytes(45402, b"anim.gif"),
                field_bytes(45503, &binary_md5),
            ],
        );
        let segs = parse_msg_body(&body(&[image, image_with_primary, image_binary])).unwrap();
        assert!(matches!(&segs[0], Segment::Image { md5, .. } if md5 == &legacy_md5));
        assert!(matches!(&segs[1], Segment::Image { md5, .. } if md5 == &"ab".repeat(16)));
        assert!(matches!(&segs[2], Segment::Image { md5, .. } if md5 == &"ff".repeat(16)));
    }

    #[test]
    fn malformed_blob_is_error() {
        assert!(parse_msg_body(&[0x80, 0x80]).is_err());
    }

    #[test]
    fn huge_content_type_is_unknown_not_truncated() {
        // 2^32 + 1 截断为 i32 会变成 1（Text），应当保持为 Unknown
        let raw = (1u64 << 32) + 1;
        let mut c = field_varint(45002, raw);
        c.extend(field_bytes(45101, b"x"));
        let segs = parse_msg_body(&body(&[c])).unwrap();
        assert!(matches!(
            &segs[0],
            Segment::Unknown { content_type, .. } if *content_type == raw as i64
        ));
    }

    #[test]
    fn voice_duration_overflow_is_none() {
        let c = content(4, &[field_varint(45906, i64::MAX as u64)]);
        let segs = parse_msg_body(&body(&[c])).unwrap();
        assert!(matches!(
            &segs[0],
            Segment::Voice {
                duration_ms: None,
                ..
            }
        ));
        let c = content(4, &[field_varint(45906, 3)]);
        let segs = parse_msg_body(&body(&[c])).unwrap();
        assert!(matches!(
            &segs[0],
            Segment::Voice {
                duration_ms: Some(3000),
                ..
            }
        ));
    }

    #[test]
    fn json_value_handles_escapes() {
        let j = r#"{"text":"他说 \"你好\" \\ ok\n\u4e2d\ud83d\ude00"}"#;
        assert_eq!(
            json_value(j, "text").as_deref(),
            Some("他说 \"你好\" \\ ok\n中\u{1F600}")
        );
        assert_eq!(json_value(r#"{"a":"x"#, "a"), None);
    }

    #[test]
    fn string_with_control_bytes_prefers_protobuf() {
        // 外层是合法 UTF-8 但含 0x05 长度字节：应解析出内层字符串
        let inner = field_bytes(1, b"hello");
        assert!(std::str::from_utf8(&inner).is_ok());
        assert_eq!(string_from_bytes(&inner, 0), "hello");
        // 普通文本（含换行/制表符）保持原样
        assert_eq!(string_from_bytes(b"a\tb\nc", 0), "a\tb\nc");
        // 含控制字符但不是 protobuf 的文本，回退为原文
        assert_eq!(string_from_bytes(b"\x01\x01", 0), "\u{1}\u{1}");
    }

    #[test]
    fn empty_blob_is_empty() {
        assert!(parse_msg_body(&[]).unwrap().is_empty());
    }

    #[test]
    fn parses_nested_forward_cache() {
        let nested_ark = content(16, &[field_bytes(48602, b"<msg action=\"viewMultiMsg\"/>")]);
        let mid_msg = [
            field_varint(40001, 11),
            field_bytes(40020, b"u_mid"),
            field_varint(40033, 10001),
            field_varint(40050, 1700000001),
            field_bytes(40093, b"Bob"),
            field_bytes(40800, &nested_ark),
            field_bytes(40900, &leaf_msg()),
        ]
        .concat();
        let top_ark = content(16, &[field_bytes(48602, b"<msg action=\"viewMultiMsg\"/>")]);
        let top_msg = [
            field_varint(40001, 10),
            field_bytes(40020, b"u_top"),
            field_varint(40033, 10000),
            field_varint(40050, 1700000000),
            field_bytes(40093, b"Alice"),
            field_bytes(40800, &top_ark),
            field_bytes(40900, &mid_msg),
        ]
        .concat();
        let column = field_bytes(40900, &top_msg);

        let msgs = parse_cached_messages(&column);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].msg_id, 10);
        assert_eq!(msgs[0].sender_name, "Alice");
        let Segment::Ark { cached, .. } = &msgs[0].segments[0] else {
            panic!("expected top Ark segment");
        };
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].msg_id, 11);
        assert_eq!(cached[0].sender_name, "Bob");
        let Segment::Ark { cached: leaf, .. } = &cached[0].segments[0] else {
            panic!("expected nested Ark segment");
        };
        assert_eq!(leaf.len(), 1);
        assert_eq!(leaf[0].sender_name, "Leaf");
        assert!(matches!(
            &leaf[0].segments[0],
            Segment::Text { text, .. } if text == "deep text"
        ));
    }

    #[test]
    fn cache_budget_reports_truncation() {
        let mut column = Vec::new();
        for id in 1..=3i64 {
            let msg = [
                field_varint(40001, id as u64),
                field_bytes(40093, b"U"),
                field_bytes(40800, &content(1, &[field_bytes(45101, b"x")])),
            ]
            .concat();
            column.extend(field_bytes(40900, &msg));
        }
        let mut budget = 2;
        let parsed = parse_cached_messages_with_budget(&column, &mut budget);
        assert_eq!(parsed.messages.len(), 2);
        assert!(parsed.truncated);
        assert_eq!(budget, 0);

        let mut budget = 10;
        let parsed = parse_cached_messages_with_budget(&column, &mut budget);
        assert_eq!(parsed.messages.len(), 3);
        assert!(!parsed.truncated);
        assert_eq!(budget, 7);
    }

    #[test]
    fn promotes_child_only_cache_container() {
        let container = field_bytes(40900, &leaf_msg());
        let column = field_bytes(40900, &container);
        let msgs = parse_cached_messages(&column);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].msg_id, 12);
        assert_eq!(msgs[0].sender_name, "Leaf");
        assert!(matches!(
            &msgs[0].segments[0],
            Segment::Text { text, .. } if text == "deep text"
        ));
    }

    fn leaf_msg() -> Vec<u8> {
        [
            field_varint(40001, 12),
            field_bytes(40093, b"Leaf"),
            field_bytes(40800, &content(1, &[field_bytes(45101, b"deep text")])),
        ]
        .concat()
    }
}
