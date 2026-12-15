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
    },
    Voice {
        md5: String,
        file_name: String,
        local_path: Option<String>,
        duration_ms: Option<i64>,
    },
    Video {
        md5: String,
        file_name: String,
        local_path: Option<String>,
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
    },
    RichText {
        text: String,
    },
    Ark {
        xml: String,
        name: String,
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
