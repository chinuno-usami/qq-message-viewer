//! UI 状态层与可选 GPUI 桌面视图（feature `gpui`）。

pub mod state;

#[cfg(feature = "gpui")]
pub mod app;
#[cfg(feature = "gpui")]
pub mod theme;

pub use state::UiState;
