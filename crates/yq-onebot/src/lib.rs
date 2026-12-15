// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! yq-onebot —— OneBot11 协议层（正向 + 反向 WebSocket）
//!
//! 只做协议收发，不含 QQ 业务逻辑（见 yq-qq）。

pub mod protocol;
pub mod ws;

pub use protocol::{
    Action, ApiResponse, DeleteMsg, Event, MAX_MESSAGE_CHARS, SendGroupMsg, SendPrivateMsg,
    split_message,
};
pub use ws::{ActionStream, EventStream, Mode, OneBotConnection, ResponseStream, connect};
