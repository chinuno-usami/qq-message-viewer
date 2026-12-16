//! 可选导出：独立 HTML / MHTML（图片内嵌）。不联网，只读取本地已解析的媒体路径。

use std::fmt::Write as _;
use std::io::{BufWriter, Read, Write as IoWrite};
use std::path::{Path, PathBuf};

use crate::error::{CoreError, CoreResult};
use crate::model::{Message, Segment, Session};

const BASE64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(BASE64_TABLE[((n >> 18) & 63) as usize] as char);
        out.push(BASE64_TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(BASE64_TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(BASE64_TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn html_md5_meta(md5: &str) -> String {
    let md5 = md5.trim();
    if md5.is_empty() {
        String::new()
    } else {
        format!("md5={}", html_escape(md5))
    }
}

fn html_join_meta(parts: &[String]) -> String {
    parts
        .iter()
        .filter(|p| !p.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(" · ")
}

struct Resource {
    cid: String,
    mime: String,
    /// 资源文件路径（写出时才读取并编码）
    path: PathBuf,
}

/// 图片显示尺寸：宽度上限 320，高度按同比例缩放，避免变形。
fn scaled_size(width: i64, height: i64) -> Option<(i64, i64)> {
    if width <= 0 || height <= 0 {
        return None;
    }
    if width <= 320 {
        return Some((width, height));
    }
    // i128 防止极端尺寸相乘溢出
    let h = ((height as i128 * 320 + width as i128 / 2) / width as i128).max(1) as i64;
    Some((320, h))
}

enum MediaMode<'a> {
    File,
    Mhtml(&'a mut Vec<Resource>),
}

fn mime_for_ext(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

fn file_uri(path: &str) -> String {
    let p = path.replace('\\', "/");
    let trimmed = p.trim_start_matches('/');
    let mut out = String::from("file:///");
    for &b in trimmed.as_bytes() {
        let keep =
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/' | b':');
        if keep {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{:02X}", b));
        }
    }
    out
}

fn render_segments(mode: &mut MediaMode<'_>, segs: &[Segment], out: &mut String) {
    for seg in segs {
        match seg {
            Segment::Text { text, .. } => {
                let _ = write!(
                    out,
                    "<div class=\"text\">{}</div>",
                    html_escape(text).replace('\n', "<br>")
                );
            }
            Segment::Image {
                md5,
                file_name,
                local_path,
                width,
                height,
                ..
            } => {
                let resolved = local_path.as_deref().filter(|p| Path::new(p).is_file());
                if let Some(path) = resolved {
                    let name = if file_name.is_empty() {
                        path
                    } else {
                        file_name.as_str()
                    };
                    let mime = mime_for_ext(name);
                    if mime.starts_with("image/") {
                        match mode {
                            MediaMode::File => {
                                let _ = write!(
                                    out,
                                    "<div class=\"media\"><img src=\"{}\" alt=\"{}\"{}></div>",
                                    html_escape(&file_uri(path)),
                                    html_escape(name),
                                    match scaled_size(*width, *height) {
                                        Some((w, h)) => format!(" width=\"{}\" height=\"{}\" style=\"max-width:320px;height:auto\"", w, h),
                                        None => " style=\"max-width:320px\"".into(),
                                    }
                                );
                            }
                            MediaMode::Mhtml(resources) => {
                                // 以文件内容的 magic 字节确定 MIME，不信任消息里的扩展名，
                                // 避免把非图片文件内嵌进导出。
                                // 这里只读文件头嗅探；内容在写出阶段逐个流式编码，避免同时驻留内存。
                                if let Some(sniffed) = sniff_file_mime(Path::new(path)) {
                                    let cid = format!("img{}", resources.len());
                                    resources.push(Resource {
                                        cid: cid.clone(),
                                        mime: sniffed.to_string(),
                                        path: PathBuf::from(path),
                                    });
                                    let _ = write!(out, "<div class=\"media\"><img src=\"cid:{}\" alt=\"{}\" style=\"max-width:320px;height:auto\"></div>", cid, html_escape(name));
                                } else {
                                    let _ = write!(
                                        out,
                                        "<div class=\"placeholder\">[图片 {} 读取失败]</div>",
                                        html_escape(name)
                                    );
                                }
                            }
                        }
                        continue;
                    }
                }
                let meta = html_join_meta(&[format!("{}x{}", width, height), html_md5_meta(md5)]);
                let _ = write!(
                    out,
                    "<div class=\"placeholder\">[图片 {} {}]</div>",
                    html_escape(file_name),
                    meta
                );
            }
            Segment::File {
                name,
                size,
                md5,
                local_path,
                ..
            } => {
                let meta = html_join_meta(&[format!("{size} bytes"), html_md5_meta(md5)]);
                let _ = write!(
                    out,
                    "<div class=\"card\"><b>文件</b> {} <span class=\"meta\">{}</span>{}</div>",
                    html_escape(name),
                    meta,
                    local_path
                        .as_ref()
                        .map(|p| format!("<div class=\"meta\">{}</div>", html_escape(p)))
                        .unwrap_or_default()
                );
            }
            Segment::Voice {
                md5,
                file_name,
                duration_ms,
                local_path,
                ..
            } => {
                let meta = html_join_meta(&[
                    duration_ms
                        .map(|d| format!("{:.1}s", d as f64 / 1000.0))
                        .unwrap_or_default(),
                    html_md5_meta(md5),
                ]);
                let _ = write!(
                    out,
                    "<div class=\"card\"><b>语音</b> {} <span class=\"meta\">{}</span>{}</div>",
                    html_escape(file_name),
                    meta,
                    local_path
                        .as_ref()
                        .map(|p| format!("<div class=\"meta\">{}</div>", html_escape(p)))
                        .unwrap_or_default()
                );
            }
            Segment::Video {
                file_name,
                md5,
                width,
                height,
                duration,
                local_path,
                ..
            } => {
                let meta = html_join_meta(&[
                    format!("{width}x{height}"),
                    format!("{}s", duration.unwrap_or(0)),
                    html_md5_meta(md5),
                ]);
                let _ = write!(
                    out,
                    "<div class=\"card\"><b>视频</b> {} <span class=\"meta\">{}</span>{}</div>",
                    html_escape(file_name),
                    meta,
                    local_path
                        .as_ref()
                        .map(|p| format!("<div class=\"meta\">{}</div>", html_escape(p)))
                        .unwrap_or_default()
                );
            }
            Segment::Face { id, text } => {
                let _ = write!(
                    out,
                    "<div class=\"card\">[QQ表情 {} {}]</div>",
                    id,
                    html_escape(text)
                );
            }
            Segment::MarketFace { name, pack_id, .. } => {
                let _ = write!(
                    out,
                    "<div class=\"card\">[商城表情 {} pack={}]</div>",
                    html_escape(name),
                    html_escape(pack_id)
                );
            }
            Segment::Reply {
                target_msg_id,
                target_time,
                summary,
                sender_name,
                inner,
                ..
            } => {
                out.push_str("<blockquote class=\"reply\">");
                let _ = write!(
                    out,
                    "<div class=\"reply-head\">引用 #{} {} {}</div>",
                    target_msg_id,
                    fmt_time(*target_time),
                    html_escape(sender_name)
                );
                if !summary.is_empty() {
                    let _ = write!(
                        out,
                        "<div class=\"reply-body\">{}</div>",
                        html_escape(summary)
                    );
                } else {
                    render_segments(mode, inner, out);
                }
                out.push_str("</blockquote>");
            }
            Segment::GrayTip { text } => {
                let _ = write!(out, "<div class=\"graytip\">{}</div>", html_escape(text));
            }
            Segment::Forward { json, .. } => {
                let mut preview = json.chars().take(300).collect::<String>();
                if json.chars().count() > 300 {
                    preview.push('…');
                }
                let _ = write!(
                    out,
                    "<div class=\"card\"><b>合并转发/卡片</b><pre class=\"json\">{}</pre></div>",
                    html_escape(&preview)
                );
            }
            Segment::RichText { text } => {
                let _ = write!(
                    out,
                    "<div class=\"text\">{}</div>",
                    html_escape(text).replace('\n', "<br>")
                );
            }
            Segment::Ark { xml, name, .. } => {
                let brief = extract_xml_attr(xml, "brief")
                    .unwrap_or_else(|| xml.chars().take(120).collect());
                let _ = write!(
                    out,
                    "<div class=\"card\"><b>卡片</b> {} <span class=\"meta\">{}</span></div>",
                    html_escape(&brief),
                    html_escape(name)
                );
            }
            Segment::RedBag { summary } => {
                let _ = write!(
                    out,
                    "<div class=\"card\"><b>红包</b> {}</div>",
                    html_escape(summary)
                );
            }
            Segment::Call {
                call_type,
                duration,
                summary,
            } => {
                let _ = write!(
                    out,
                    "<div class=\"card\"><b>通话</b> type={} {}s {}</div>",
                    call_type,
                    duration,
                    html_escape(summary)
                );
            }
            Segment::Unknown {
                content_type,
                raw_len,
            } => {
                let _ = write!(
                    out,
                    "<div class=\"placeholder\">[未知消息段 type={} {} bytes]</div>",
                    content_type, raw_len
                );
            }
            Segment::Corrupted { msg_id } => {
                let _ = write!(
                    out,
                    "<div class=\"placeholder\">[消息内容损坏 #{}]</div>",
                    msg_id
                );
            }
        }
    }
}

fn extract_xml_attr(xml: &str, attr: &str) -> Option<String> {
    let pat = format!("{}=\"", attr);
    let pos = xml.find(&pat)?;
    let rest = &xml[pos + pat.len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn render_message(mode: &mut MediaMode<'_>, m: &Message, out: &mut String) {
    let cls = if m.is_self {
        "msg self"
    } else if m.sender_uid.is_empty() {
        "msg system"
    } else {
        "msg other"
    };
    let who = if m.is_self {
        "我".to_string()
    } else if !m.sender_card.is_empty() {
        m.sender_card.clone()
    } else if !m.sender_name.is_empty() {
        m.sender_name.clone()
    } else if m.sender_qq != 0 {
        m.sender_qq.to_string()
    } else {
        m.sender_uid.clone()
    };
    let _ = write!(out, "<div class=\"{}\"><div class=\"head\"><span class=\"who\">{}</span><span class=\"time\">{}</span><span class=\"seq\">#{}</span></div><div class=\"bubble\">",
        cls, html_escape(&who), fmt_time(m.time), m.msg_id);
    if m.segments.is_empty() {
        out.push_str("<div class=\"graytip\">[空消息 / 系统占位]</div>");
    } else {
        render_segments(mode, &m.segments, out);
    }
    out.push_str("</div></div>\n");
}

const CSS: &str = r#"
body{margin:0;background:#f2f3f5;color:#1f2329;font-family:-apple-system,"Segoe UI","Microsoft YaHei",sans-serif}
header{padding:16px 24px;background:#fff;border-bottom:1px solid #dcdfe6;position:sticky;top:0;z-index:5}
header h1{margin:0;font-size:18px}
header .meta{color:#86909c;font-size:12px;margin-top:4px}
main{max-width:980px;margin:0 auto;padding:16px}
.msg{display:flex;flex-direction:column;margin:10px 0}
.msg.self{align-items:flex-end}
.msg.other{align-items:flex-start}
.msg.system{align-items:center}
.msg .head{font-size:12px;color:#86909c;margin-bottom:2px}
.msg .head .who{margin-right:6px;color:#4e5969}
.msg .head .seq{display:none}
.bubble{max-width:72%;background:#fff;border-radius:8px;padding:8px 12px;box-shadow:0 1px 2px rgba(0,0,0,.06);word-break:break-word;white-space:pre-wrap}
.msg.self .bubble{background:#d6e4ff}
.msg.system .bubble{background:transparent;box-shadow:none;color:#86909c;font-size:12px;max-width:90%}
.text{line-height:1.5}
.media{margin:4px 0}
.media img{max-width:320px;height:auto;border-radius:6px}
.placeholder,.card{font-size:13px;color:#4e5969;background:#f7f8fa;border:1px solid #e5e6eb;border-radius:6px;padding:6px 8px;margin:4px 0}
.card .meta{color:#86909c;font-size:12px;margin-left:6px}
.graytip{font-size:12px;color:#86909c;text-align:center;padding:2px 0}
.reply{border-left:3px solid #c9cdd4;margin:4px 0;padding:4px 8px;background:#f7f8fa;color:#4e5969}
.reply-head{font-size:12px;color:#86909c}
.json{white-space:pre-wrap;word-break:break-all;font-size:11px;margin:4px 0 0}
"#;

fn render_document(session: &Session, messages: &[Message], mode: &mut MediaMode<'_>) -> String {
    let mut out = String::new();
    let _ = write!(out, "<!DOCTYPE html>\n<html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><title>{}</title><style>{}</style></head><body>\n",
        html_escape(&session.title), CSS);
    let _ = write!(out, "<header><h1>{}</h1><div class=\"meta\">{:?} · {} 条消息 · chat_id={} · 只读导出</div></header>\n<main>\n",
        html_escape(&session.title), session.kind, messages.len(), session.id.chat_id);
    for m in messages {
        render_message(mode, m, &mut out);
    }
    out.push_str("</main></body></html>\n");
    out
}

/// 渲染独立 HTML（媒体使用本地 file:/// 链接；在 MHTML 中会内嵌）。
pub fn render_html(session: &Session, messages: &[Message]) -> String {
    let mut mode = MediaMode::File;
    render_document(session, messages, &mut mode)
}

pub fn export_html_file(path: &Path, session: &Session, messages: &[Message]) -> CoreResult<()> {
    let html = render_html(session, messages);
    std::fs::write(path, html.as_bytes()).map_err(CoreError::Io)
}

/// 导出 MHTML（multipart/related），把已定位到的图片以 base64 内嵌。
///
/// 流式写出：资源逐个打开、分块 base64 编码后立即写入文件，峰值内存只含 HTML 正文和一个分块。
pub fn export_mhtml_file(path: &Path, session: &Session, messages: &[Message]) -> CoreResult<()> {
    let mut resources: Vec<Resource> = Vec::new();
    let html = {
        let mut mode = MediaMode::Mhtml(&mut resources);
        render_document(session, messages, &mut mode)
    };
    let boundary = unique_boundary(&html, &resources);
    let file = std::fs::File::create(path).map_err(CoreError::Io)?;
    let mut out = BufWriter::new(file);
    write_mhtml(&mut out, &boundary, &html, &resources).map_err(CoreError::Io)?;
    out.flush().map_err(CoreError::Io)
}

fn write_mhtml<W: IoWrite>(
    out: &mut W,
    boundary: &str,
    html: &str,
    resources: &[Resource],
) -> std::io::Result<()> {
    out.write_all(b"MIME-Version: 1.0\r\n")?;
    write!(
        out,
        "Content-Type: multipart/related; boundary=\"{}\"; type=\"text/html\"\r\n\r\n",
        boundary
    )?;
    // HTML 正文用 base64：消息内容里的换行/伪造 boundary 无法突破 MIME 结构，
    // 同时满足 RFC 5322 行长限制。
    write!(out, "--{}\r\nContent-Type: text/html; charset=\"utf-8\"\r\nContent-Transfer-Encoding: base64\r\nContent-Location: https://qq-viewer.local/index.html\r\n\r\n", boundary)?;
    write_base64_lines(out, &mut html.as_bytes())?;
    out.write_all(b"\r\n")?;
    for r in resources {
        // 渲染后文件被删除/不可读：跳过该资源，不输出半截部件
        let Ok(mut f) = std::fs::File::open(&r.path) else {
            continue;
        };
        // RFC 2392：Content-ID 与 HTML 中的 cid:x 引用对应
        write!(out, "--{}\r\nContent-Type: {}\r\nContent-Transfer-Encoding: base64\r\nContent-ID: <{}>\r\n\r\n", boundary, r.mime, r.cid)?;
        write_base64_lines(out, &mut f)?;
        out.write_all(b"\r\n")?;
    }
    write!(out, "--{}--\r\n", boundary)
}

/// 分块读取并以每行 76 字符（57 字节）写出 base64。
fn write_base64_lines<R: Read, W: IoWrite>(out: &mut W, src: &mut R) -> std::io::Result<()> {
    const LINE: usize = 57;
    let mut buf = vec![0u8; LINE * 1024];
    loop {
        // 填满缓冲区（或到 EOF），保证只有最后一块可能不是 57 的倍数
        let mut filled = 0;
        while filled < buf.len() {
            match src.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        for line in buf[..filled].chunks(LINE) {
            out.write_all(base64_encode(line).as_bytes())?;
            out.write_all(b"\r\n")?;
        }
        if filled < buf.len() {
            return Ok(());
        }
    }
}

/// 读取文件头并嗅探图片 MIME。
fn sniff_file_mime(path: &Path) -> Option<&'static str> {
    let mut head = [0u8; 16];
    let mut f = std::fs::File::open(path).ok()?;
    let mut n = 0;
    while n < head.len() {
        match f.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => return None,
        }
    }
    sniff_image_mime(&head[..n])
}

/// 生成本次导出唯一的 MIME boundary（不出现在任何正文中）。
/// 正文已 base64 编码，含 `=_` 的 boundary 本就不可能与 base64 字符集碰撞，这里再做一次显式校验。
fn unique_boundary(html: &str, resources: &[Resource]) -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    loop {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        h.write_usize(resources.len());
        let b = format!("----=_NextPart_QQ_VIEWER_{:016x}", h.finish());
        if !html.contains(&b) && !resources.iter().any(|r| r.cid.contains(&b)) {
            return b;
        }
    }
}

/// 按文件头 magic 字节识别常见图片格式。
fn sniff_image_mime(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else if b.starts_with(b"BM") {
        Some("image/bmp")
    } else {
        None
    }
}

/// 9999-12-31 23:59:59（UTC+8 本地秒数），超出则不格式化
const MAX_FMT_SECS: i64 = 253_402_300_799;

fn fmt_time(ts: i64) -> String {
    if ts <= 0 {
        return "-".into();
    }
    // 极端时间戳（损坏数据）加时区偏移可能溢出；年份超出 4 位也视为无效
    let Some(secs) = ts.checked_add(8 * 3600) else {
        return "-".into();
    };
    if secs > MAX_FMT_SECS {
        return "-".into();
    }
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if mo <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", year, mo, d, h, m, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_basic() {
        assert_eq!(base64_encode(b"Man"), "TWFu");
        assert_eq!(base64_encode(b"Ma"), "TWE=");
        assert_eq!(base64_encode(b""), "");
    }

    #[test]
    fn file_uri_percent_encodes_reserved_and_non_ascii() {
        assert_eq!(
            file_uri("/home/u/Pic/a b%20?x#y/中.png"),
            "file:///home/u/Pic/a%20b%2520%3Fx%23y/%E4%B8%AD.png"
        );
        assert_eq!(file_uri(r"C:\Users\x\a.png"), "file:///C:/Users/x/a.png");
    }

    #[test]
    fn html_escapes_and_renders() {
        let sid = crate::model::SessionId {
            table: "c2c_msg_table".into(),
            chat_id: 1,
            peer_uid: "u".into(),
            peer_qq: 2,
        };
        let session = Session {
            id: sid.clone(),
            kind: crate::model::SessionKind::C2c,
            title: "<聊天>".into(),
            last_msg_time: 0,
            last_msg_id: 0,
            msg_count: 1,
            damaged: false,
        };
        let msg = Message {
            msg_id: 1,
            seq: 1,
            session: sid,
            time: 1700000000,
            date_bucket: 0,
            sender_uid: "u_x".into(),
            sender_qq: 2,
            sender_name: "a<b".into(),
            sender_card: String::new(),
            is_self: false,
            outer_type: 2,
            chat_type: 1,
            segments: vec![Segment::Text {
                text: "hi <script>\nline2".into(),
                at_qq: None,
                at_uid: None,
            }],
        };
        let html = render_html(&session, &[msg]);
        assert!(html.contains("&lt;聊天&gt;"));
        assert!(html.contains("hi &lt;script&gt;<br>line2"));
        assert!(!html.contains("<script>"));
    }

    #[test]
    fn mhtml_resists_boundary_injection_and_sniffs_images() {
        let dir = std::env::temp_dir().join(format!("qq-mhtml-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let fake = dir.join("fake.png");
        std::fs::write(&fake, b"not an image: secret").unwrap();
        let real = dir.join("real.bin");
        std::fs::write(&real, b"\x89PNG\r\n\x1a\nrest").unwrap();
        let sid = crate::model::SessionId {
            table: "c2c_msg_table".into(),
            chat_id: 1,
            peer_uid: "u".into(),
            peer_qq: 2,
        };
        let session = Session {
            id: sid.clone(),
            kind: crate::model::SessionKind::C2c,
            title: "t".into(),
            last_msg_time: 0,
            last_msg_id: 0,
            msg_count: 1,
            damaged: false,
        };
        let img = |p: &std::path::Path| Segment::Image {
            md5: String::new(),
            file_name: "x.png".into(),
            width: 0,
            height: 0,
            local_path: Some(p.to_string_lossy().to_string()),
            raw_local_path: None,
            size: 0,
        };
        let injected =
            "a\r\n------=_NextPart_QQ_VIEWER\r\nContent-Type: text/html\r\n\r\n<script>x</script>";
        let msg = Message {
            msg_id: 1,
            seq: 1,
            session: sid,
            time: 1700000000,
            date_bucket: 0,
            sender_uid: "u_x".into(),
            sender_qq: 2,
            sender_name: "n".into(),
            sender_card: String::new(),
            is_self: false,
            outer_type: 2,
            chat_type: 1,
            segments: vec![
                Segment::Text {
                    text: injected.into(),
                    at_qq: None,
                    at_uid: None,
                },
                img(&fake),
                img(&real),
            ],
        };
        let out_path = dir.join("out.mhtml");
        export_mhtml_file(&out_path, &session, &[msg]).unwrap();
        let out = std::fs::read_to_string(&out_path).unwrap();
        // 正文 base64 编码：原始文本不以明文出现，伪造头无法生效
        assert!(!out.contains("<script>"));
        assert!(!out.contains("Content-Type: text/html\r\n\r\n"));
        assert!(out.lines().all(|l| l.len() <= 998));
        // 非图片内容不嵌入，真实 PNG 嵌入且 MIME 来自 magic
        assert!(!out.contains(&base64_encode(b"not an image: secret")));
        assert_eq!(out.matches("Content-Type: image/png").count(), 1);
        // 标准 Content-ID 头与 HTML 中 cid: 引用一致
        assert!(out.contains("Content-ID: <img0>\r\n"));
        assert!(!out.contains("Content-Location: cid:"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fmt_time_boundaries_do_not_panic() {
        assert_eq!(fmt_time(0), "-");
        assert_eq!(fmt_time(-1), "-");
        assert_eq!(fmt_time(i64::MIN), "-");
        assert_eq!(fmt_time(i64::MAX), "-");
        assert_eq!(fmt_time(i64::MAX - 8 * 3600), "-");
        assert_eq!(fmt_time(1), "1970-01-01 08:00:01");
        assert_eq!(fmt_time(1700000000), "2023-11-15 06:13:20");
        // 本地时间 9999-12-31 23:59:59 为最大可格式化值
        assert_eq!(fmt_time(MAX_FMT_SECS - 8 * 3600), "9999-12-31 23:59:59");
        assert_eq!(fmt_time(MAX_FMT_SECS - 8 * 3600 + 1), "-");
    }

    #[test]
    fn image_size_scales_proportionally() {
        assert_eq!(scaled_size(0, 100), None);
        assert_eq!(scaled_size(100, -1), None);
        assert_eq!(scaled_size(200, 100), Some((200, 100)));
        assert_eq!(scaled_size(640, 480), Some((320, 240)));
        assert_eq!(scaled_size(10000, 1), Some((320, 1)));
        assert_eq!(scaled_size(i64::MAX, i64::MAX), Some((320, 320)));
    }

    #[test]
    fn base64_stream_matches_oneshot() {
        // 跨分块边界（57*1024）的数据应与一次性编码再按 76 切行的结果一致
        let data: Vec<u8> = (0..(57 * 1024 * 2 + 100))
            .map(|i| (i * 7 % 251) as u8)
            .collect();
        let mut out = Vec::new();
        write_base64_lines(&mut out, &mut data.as_slice()).unwrap();
        let mut expect = String::new();
        for c in base64_encode(&data).as_bytes().chunks(76) {
            expect.push_str(std::str::from_utf8(c).unwrap());
            expect.push_str("\r\n");
        }
        assert_eq!(String::from_utf8(out).unwrap(), expect);
    }
}
