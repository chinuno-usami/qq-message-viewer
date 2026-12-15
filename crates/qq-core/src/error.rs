use std::fmt;

/// qq-core 统一错误类型（分类供 UI/CLI 提示）。
#[derive(Debug)]
pub enum CoreError {
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    /// 加密库但未提供密钥。
    MissingKey {
        path: String,
    },
    /// 密钥错误（SQLCipher 校验失败）。
    WrongKey(String),
    /// 不是 NTQQ 数据库（无 1024 头且不是明文 SQLite）。
    NotNtDatabase(String),
    /// 页面损坏（database disk image is malformed 等），可按区间降级。
    DatabaseCorrupt(String),
    MissingTable(String),
    /// 存在未合并的 -wal，直接只读打开会丢失最新事务，需要先关闭 QQ/快照。
    HotWal {
        path: String,
        wal: String,
    },
    InvalidWire(String),
    InvalidKey(String),
    /// 本地密钥保存/读取失败（DPAPI 或配置文件）。
    KeyStore(String),
    /// 可选的内存密钥提取失败。
    MemoryScan(String),
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CoreError::Io(e) => write!(f, "IO 错误: {}", e),
            CoreError::Sqlite(e) => write!(f, "SQLite 错误: {}", e),
            CoreError::MissingKey { path } => write!(f, "加密数据库 {} 需要密钥", path),
            CoreError::WrongKey(m) => write!(f, "密钥错误或数据库损坏: {}", m),
            CoreError::NotNtDatabase(m) => write!(f, "不是 NTQQ 数据库: {}", m),
            CoreError::DatabaseCorrupt(m) => write!(f, "数据库页面损坏: {}", m),
            CoreError::MissingTable(t) => write!(f, "缺少表 {}", t),
            CoreError::HotWal { path, wal } => write!(f, "检测到未合并的 WAL 文件 {}（数据库 {}）。为避免丢失最新消息，请先关闭 QQ 让其完成 checkpoint；如仅需读取主库旧快照，可在界面确认忽略 WAL 或使用 CLI --ignore-wal（会缺少 WAL 中尚未合并的最新消息）", wal, path),
            CoreError::InvalidWire(m) => write!(f, "Protobuf wire 解析失败: {}", m),
            CoreError::InvalidKey(m) => write!(f, "密钥无效: {}", m),
            CoreError::KeyStore(m) => write!(f, "密钥保存失败: {}", m),
            CoreError::MemoryScan(m) => write!(f, "进程内存密钥提取失败: {}", m),
        }
    }
}
impl std::error::Error for CoreError {}
impl From<std::io::Error> for CoreError {
    fn from(e: std::io::Error) -> Self {
        CoreError::Io(e)
    }
}
impl From<rusqlite::Error> for CoreError {
    fn from(e: rusqlite::Error) -> Self {
        CoreError::classify_sqlite(e)
    }
}

impl CoreError {
    pub fn classify_sqlite(e: rusqlite::Error) -> Self {
        let msg = e.to_string();
        let low = msg.to_lowercase();
        if low.contains("malformed")
            || low.contains("disk image")
            || low.contains("database disk")
            || low.contains("disk i/o error")
            || low.contains("corrupt")
            || low.contains("short read")
        {
            CoreError::DatabaseCorrupt(msg)
        } else if low.contains("not a database")
            || low.contains("incorrect")
            || low.contains("hmac")
            || low.contains("file is encrypted")
        {
            CoreError::WrongKey(msg)
        } else {
            CoreError::Sqlite(e)
        }
    }
    pub fn is_corrupt(&self) -> bool {
        matches!(self, CoreError::DatabaseCorrupt(_))
    }
    pub fn is_wrong_key(&self) -> bool {
        matches!(self, CoreError::WrongKey(_))
    }
}

pub type CoreResult<T> = Result<T, CoreError>;
