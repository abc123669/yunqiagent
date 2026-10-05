//! yq-onebot —— OneBot11 协议层（正向 + 反向 WebSocket）
//!
//! 只做协议收发，不含 QQ 业务逻辑（见 yq-qq）。

pub mod protocol;
pub mod ws;

pub use protocol::{
    split_message, Action, ApiResponse, Event, SendGroupMsg, SendPrivateMsg, MAX_MESSAGE_CHARS,
};
pub use ws::{connect, ActionStream, EventStream, Mode, OneBotConnection};
