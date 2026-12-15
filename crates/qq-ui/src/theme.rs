//! 查看器配色（显式色值，避免依赖系统主题差异）。

use gpui::{rgb, Hsla};

pub const BG: u32 = 0xf3f4f6;
pub const SURFACE: u32 = 0xffffff;
pub const TOPBAR: u32 = 0xffffff;
pub const BORDER: u32 = 0xe5e7eb;
pub const TEXT: u32 = 0x1f2329;
pub const MUTED: u32 = 0x6b7280;
pub const SUBTLE: u32 = 0x86909c;
pub const ACCENT: u32 = 0x2563eb;
pub const ACCENT_SOFT: u32 = 0xeff6ff;
pub const SELECTED: u32 = 0xe8f0ff;
pub const HOVER: u32 = 0xf5f7fa;
pub const SELF_BUBBLE: u32 = 0xdbeafe;
pub const OTHER_BUBBLE: u32 = 0xffffff;
pub const CARD: u32 = 0xf7f8fa;
pub const DANGER: u32 = 0xdc2626;
pub const SUCCESS: u32 = 0x15803d;

pub fn bg() -> Hsla {
    rgb(BG).into()
}
pub fn surface() -> Hsla {
    rgb(SURFACE).into()
}
pub fn border() -> Hsla {
    rgb(BORDER).into()
}
pub fn text() -> Hsla {
    rgb(TEXT).into()
}
pub fn muted() -> Hsla {
    rgb(MUTED).into()
}
pub fn accent() -> Hsla {
    rgb(ACCENT).into()
}
pub fn danger() -> Hsla {
    rgb(DANGER).into()
}
