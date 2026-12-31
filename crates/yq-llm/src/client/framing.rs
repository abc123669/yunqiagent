//! Incremental, bounded strict UTF-8 SSE line framing.

/// Maximum bytes retained for an incomplete SSE line.
pub const MAX_STREAM_BUFFER_BYTES: usize = 32 * 1024 * 1024;

/// 单条 SSE 行的字节上限。
///
/// 真实事件（含超长工具参数 JSON）远小于此；16MiB 单行只为「无换行洪水」设卡。
pub const MAX_STREAM_LINE_BYTES: usize = 16 * 1024 * 1024;

/// [`SseFramer::push`] 的失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseFramingError {
    /// 行内出现非法 UTF-8 字节：终止流，**绝不** lossy 替换成 U+FFFD 塞进历史。
    InvalidUtf8 {
        /// 有效前缀长度（provider 真发了非法字节的位置）
        valid_up_to: usize,
    },
    /// 未闭合行超长（provider 不发换行）。
    LineOverflow { limit: usize },
    /// 整个 buffer 超限。
    BufferOverflow { limit: usize },
}

impl SseFramingError {
    pub(super) fn describe(&self) -> String {
        match self {
            Self::InvalidUtf8 { valid_up_to } => format!(
                "provider stream contained invalid UTF-8 bytes in a complete SSE line (valid up to byte {valid_up_to})"
            ),
            Self::LineOverflow { limit } => {
                format!("provider stream sent a single SSE line longer than the {limit}-byte limit")
            }
            Self::BufferOverflow { limit } => format!(
                "provider stream buffered more than the {limit}-byte limit without a line break"
            ),
        }
    }
}

/// Retains only incomplete lines. Complete lines are decoded directly from the
/// current chunk; fragmented UTF-8 is decoded only after a newline.
#[derive(Debug)]
pub struct SseFramer {
    buffer: Vec<u8>,
    max_buffer_bytes: usize,
    max_line_bytes: usize,
    /// 测试专用：换行扫描走过的字节数，用于**确定性地**锁定复杂度
    /// （计时断言在 CI 上不可靠，这里改为直接数扫描步数）。
    #[cfg(test)]
    scan_steps: usize,
    #[cfg(test)]
    copied_bytes: usize,
}

impl SseFramer {
    pub fn new(max_buffer_bytes: usize, max_line_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            max_buffer_bytes,
            max_line_bytes,
            #[cfg(test)]
            scan_steps: 0,
            #[cfg(test)]
            copied_bytes: 0,
        }
    }

    /// 测试用小上限：覆盖「无换行洪水 / 超长行」不必真灌 16MiB。
    #[cfg(test)]
    pub(super) fn with_limits(max_buffer_bytes: usize, max_line_bytes: usize) -> Self {
        Self::new(max_buffer_bytes, max_line_bytes)
    }

    /// 喂入一段字节，返回其中**已完整**的行（已去掉行尾 `\n` 与 `\r`）。
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>, SseFramingError> {
        let mut lines = Vec::new();
        for segment in bytes.split_inclusive(|b| *b == b'\n') {
            #[cfg(test)]
            {
                self.scan_steps += segment.len();
            }
            let complete = segment.last() == Some(&b'\n');
            let data = if complete {
                &segment[..segment.len() - 1]
            } else {
                segment
            };
            let len = self.buffer.len().saturating_add(data.len());
            if len > self.max_line_bytes {
                return Err(SseFramingError::LineOverflow {
                    limit: self.max_line_bytes,
                });
            }
            if !complete {
                if len > self.max_buffer_bytes {
                    return Err(SseFramingError::BufferOverflow {
                        limit: self.max_buffer_bytes,
                    });
                }
                self.append_fragment(data);
                continue;
            }
            if self.buffer.is_empty() {
                lines.push(decode_line(data)?);
            } else {
                self.append_fragment(data);
                lines.push(decode_line(&self.buffer)?);
                self.buffer.clear();
            }
        }
        Ok(lines)
    }

    /// 还有多少未消费字节（未闭合行）。EOF 时非零说明 provider 最后一行没写完。
    pub fn pending_len(&self) -> usize {
        self.buffer.len()
    }

    /// 换行扫描走过的字节数（复杂度断言用）。
    #[cfg(test)]
    pub(super) fn scan_steps(&self) -> usize {
        self.scan_steps
    }

    #[cfg(test)]
    pub(super) fn copied_bytes(&self) -> usize {
        self.copied_bytes
    }

    fn append_fragment(&mut self, data: &[u8]) {
        #[cfg(test)]
        {
            self.copied_bytes += data.len();
        }
        self.buffer.extend_from_slice(data);
    }
}

fn decode_line(bytes: &[u8]) -> Result<String, SseFramingError> {
    let text = std::str::from_utf8(bytes).map_err(|error| SseFramingError::InvalidUtf8 {
        valid_up_to: error.valid_up_to(),
    })?;
    Ok(text.trim_end_matches('\r').to_string())
}
