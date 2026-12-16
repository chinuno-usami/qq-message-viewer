use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionId {
    /// c2c / group / dataline
    pub table: String,
    /// 40027（群聊=群号；私聊=本地 chatId）
    pub chat_id: i64,
    /// 40021（私聊=对方 UID；群聊=群号字符串）
    pub peer_uid: String,
    /// 40030（私聊=对方 QQ；群聊=群号）
    pub peer_qq: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SessionKind {
    C2c,
    Group,
    Dataline,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct Session {
    pub id: SessionId,
    pub kind: SessionKind,
    pub title: String,
    pub last_msg_time: i64,
    pub last_msg_id: i64,
    pub msg_count: i64,
    pub damaged: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Message {
    pub msg_id: i64,
    pub seq: i64,
    pub session: SessionId,
    pub time: i64,
    pub date_bucket: i64,
    pub sender_uid: String,
    pub sender_qq: i64,
    pub sender_name: String,
    pub sender_card: String,
    pub is_self: bool,
    pub outer_type: i64,
    pub chat_type: i64,
    pub segments: Vec<Segment>,
}

/// `40900` 列中缓存的一条转发/源消息快照（MsgCache）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct CachedMessage {
    pub msg_id: i64,
    pub seq: i64,
    pub time: i64,
    pub sender_uid: String,
    pub sender_qq: i64,
    pub sender_name: String,
    pub sender_card: String,
    pub segments: Vec<Segment>,
}

/// 把 `40900` 缓存解析出的消息链挂到第一个尚未挂载的卡片/转发段上，
/// 同时递归查找引用消息内部的卡片；不复制整棵缓存树。
pub fn attach_forward_cache(segments: &mut [Segment], cached: Vec<CachedMessage>) {
    attach_forward_cache_with_status(segments, cached, false);
}

/// 挂载缓存，并把解析截断标志同步到实际承载缓存的卡片上。
pub fn attach_forward_cache_with_status(
    segments: &mut [Segment],
    cached: Vec<CachedMessage>,
    truncated: bool,
) {
    if cached.is_empty() {
        return;
    }
    let mut pending = Some(cached);
    for seg in segments.iter_mut() {
        attach_forward_cache_segment(seg, &mut pending, truncated);
        if pending.is_none() {
            break;
        }
    }
}

fn attach_forward_cache_segment(
    seg: &mut Segment,
    pending: &mut Option<Vec<CachedMessage>>,
    truncated: bool,
) {
    let Some(cached) = pending.take() else {
        return;
    };
    match seg {
        Segment::Forward {
            cached: slot,
            cache_truncated,
            ..
        }
        | Segment::Ark {
            cached: slot,
            cache_truncated,
            ..
        } if slot.is_empty() => {
            *slot = cached;
            if truncated {
                *cache_truncated = true;
            }
        }
        Segment::Reply { inner, .. } => {
            let mut nested = Some(cached);
            for child in inner.iter_mut() {
                attach_forward_cache_segment(child, &mut nested, truncated);
                if nested.is_none() {
                    break;
                }
            }
            *pending = nested;
        }
        _ => {
            *pending = Some(cached);
        }
    }
}

/// 40800 内一条 MsgContent 解析结果（按 45002 分型）。
#[derive(Debug, Clone, Serialize)]
pub enum Segment {
    Text {
        text: String,
        at_qq: Option<i64>,
        at_uid: Option<String>,
    },
    Image {
        md5: String,
        file_name: String,
        local_path: Option<String>,
        raw_local_path: Option<String>,
        size: i64,
        width: i64,
        height: i64,
    },
    File {
        name: String,
        md5: String,
        size: i64,
        local_path: Option<String>,
        raw_local_path: Option<String>,
        /// 文件缩略图（QQ 常以文件 MD5 命名的图片缓存）
        thumb_path: Option<String>,
    },
    Voice {
        md5: String,
        file_name: String,
        local_path: Option<String>,
        duration_ms: Option<i64>,
    },
    Video {
        md5: String,
        thumb_md5: String,
        file_name: String,
        local_path: Option<String>,
        thumb_path: Option<String>,
        raw_local_path: Option<String>,
        size: i64,
        width: i64,
        height: i64,
        duration: Option<i64>,
    },
    Face {
        id: i64,
        text: String,
    },
    MarketFace {
        pack_id: String,
        resid: String,
        name: String,
        width: i64,
        height: i64,
    },
    Reply {
        target_msg_id: i64,
        target_seq: i64,
        target_time: i64,
        summary: String,
        sender_name: String,
        inner: Vec<Segment>,
    },
    GrayTip {
        text: String,
    },
    Forward {
        json: String,
        cached: Vec<CachedMessage>,
        cache_truncated: bool,
    },
    RichText {
        text: String,
    },
    Ark {
        xml: String,
        name: String,
        cached: Vec<CachedMessage>,
        cache_truncated: bool,
    },
    RedBag {
        summary: String,
    },
    Call {
        call_type: i64,
        duration: i64,
        summary: String,
    },
    Unknown {
        content_type: i64,
        raw_len: usize,
    },
    Corrupted {
        msg_id: i64,
    },
}

pub fn segment_preview(seg: &Segment) -> String {
    match seg {
        Segment::Text { text, .. } => text.clone(),
        Segment::Image { file_name, .. } => {
            if file_name.is_empty() {
                "[图片]".into()
            } else {
                format!("[图片 {}]", file_name)
            }
        }
        Segment::File { name, .. } => {
            if name.is_empty() {
                "[文件]".into()
            } else {
                format!("[文件 {}]", name)
            }
        }
        Segment::Voice { .. } => "[语音]".into(),
        Segment::Video { file_name, .. } => {
            if file_name.is_empty() {
                "[视频]".into()
            } else {
                format!("[视频 {}]", file_name)
            }
        }
        Segment::Face { id, text } => {
            if text.is_empty() {
                format!("[表情 {}]", id)
            } else {
                text.clone()
            }
        }
        Segment::MarketFace { name, .. } => {
            if name.is_empty() {
                "[商城表情]".into()
            } else {
                name.clone()
            }
        }
        Segment::Reply { summary, inner, .. } => {
            let inner_text = inner
                .iter()
                .map(segment_preview)
                .collect::<Vec<_>>()
                .join(" ");
            let body = if !summary.is_empty() {
                summary.clone()
            } else {
                inner_text
            };
            format!("[引用] {}", body)
        }
        Segment::GrayTip { text } => text.clone(),
        Segment::Forward { .. } => "[聊天记录]".into(),
        Segment::RichText { text } => text.clone(),
        Segment::Ark { name, .. } => {
            if name.is_empty() {
                "[卡片]".into()
            } else {
                format!("[卡片 {}]", name)
            }
        }
        Segment::RedBag { summary } => {
            if summary.is_empty() {
                "[红包]".into()
            } else {
                summary.clone()
            }
        }
        Segment::Call { summary, .. } => {
            if summary.is_empty() {
                "[通话记录]".into()
            } else {
                summary.clone()
            }
        }
        Segment::Unknown { content_type, .. } => format!("[未知消息 {}]", content_type),
        Segment::Corrupted { msg_id } => format!("[消息损坏 #{}]", msg_id),
    }
}

pub fn message_plain_text(msg: &Message) -> String {
    if msg.segments.is_empty() {
        return "[空消息]".into();
    }
    msg.segments
        .iter()
        .map(segment_preview)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cached_msg(id: i64) -> CachedMessage {
        CachedMessage {
            msg_id: id,
            ..Default::default()
        }
    }

    #[test]
    fn attach_forward_cache_marks_truncated_card() {
        let mut segments = vec![Segment::Forward {
            json: "{}".into(),
            cached: Vec::new(),
            cache_truncated: false,
        }];
        attach_forward_cache_with_status(&mut segments, vec![cached_msg(1)], true);
        let Segment::Forward {
            cached,
            cache_truncated,
            ..
        } = &segments[0]
        else {
            panic!("expected forward");
        };
        assert_eq!(cached.len(), 1);
        assert!(*cache_truncated);
    }

    #[test]
    fn attach_forward_cache_recurses_reply_and_uses_first_empty_slot() {
        let mut segments = vec![
            Segment::Reply {
                target_msg_id: 1,
                target_seq: 0,
                target_time: 0,
                summary: String::new(),
                sender_name: String::new(),
                inner: vec![Segment::Forward {
                    json: "{}".into(),
                    cached: Vec::new(),
                    cache_truncated: false,
                }],
            },
            Segment::Ark {
                xml: String::new(),
                name: String::new(),
                cached: Vec::new(),
                cache_truncated: false,
            },
        ];
        attach_forward_cache(&mut segments, vec![cached_msg(7)]);
        let Segment::Reply { inner, .. } = &segments[0] else {
            panic!("expected reply");
        };
        let Segment::Forward { cached, .. } = &inner[0] else {
            panic!("expected inner forward");
        };
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].msg_id, 7);
        let Segment::Ark { cached, .. } = &segments[1] else {
            panic!("expected ark");
        };
        assert!(cached.is_empty(), "只应挂载到第一个空卡片，不复制整棵树");

        // 再次挂载应跳过已占用的引用内卡片，落到下一个空卡片。
        attach_forward_cache(&mut segments, vec![cached_msg(8)]);
        let Segment::Reply { inner, .. } = &segments[0] else {
            panic!("expected reply");
        };
        let Segment::Forward { cached, .. } = &inner[0] else {
            panic!("expected inner forward");
        };
        assert_eq!(cached[0].msg_id, 7);
        let Segment::Ark { cached, .. } = &segments[1] else {
            panic!("expected ark");
        };
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].msg_id, 8);
    }
}
