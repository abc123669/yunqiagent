//! Incremental, bounded strict UTF-8 SSE line framing.

/// 流式分帧 buffer 的字节上限。
///
/// `MAX_COMPLETION_BODY_BYTES` 只管非流式；`spawn_stream_reader` 的 buffer
/// **没有任何上限** —— provider 持续下发不含 `\n` 的数据就能在 idle timeout
/// 之内把内存吃满（每条 chunk 都合法，超时永远不触发）。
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

/// SSE 分帧器：字节流 → 完整文本行。
///
/// 三条纪律：
///
/// 1. **只在行完整（`\n` 已出现）时解码**。多字节字符被 chunk 从中间切开时，
///    该字符必然落在「还没有 `\n`」的尾巴里，于是它连同后半段一起留到下个
///    chunk，攒成完整行后才解码 —— 汉字**不会**因此在行内被截断。
///    （`\n` = 0x0A 不可能是 UTF-8 后续字节，所以行边界必然与字符边界对齐。）
/// 2. **严格 UTF-8**。行内出现非法字节（provider 自己发坏，或 GBK 之类非 UTF-8
///    编码）时用 `from_utf8` 报错并终止流，不再 `String::from_utf8_lossy` ——
///    后者会把 U+FFFD 静默写进对话历史，永久污染上下文。
/// 3. **字节上限**。未闭合行与总 buffer 各有上限，超限即报错终止，
///    不给「狂发无换行数据吃满内存」留活路。
///
/// 扫描游标 `scan_from` 单调推进（换行搜索不每 chunk 从头重来），
/// 大流的分帧是 O(总字节数) 而不是 O(chunk 数 × buffer 长度)。
#[derive(Debug)]
pub struct SseFramer {
    buffer: Vec<u8>,
    scan_from: usize,
    max_buffer_bytes: usize,
    max_line_bytes: usize,
    /// 测试专用：换行扫描走过的字节数，用于**确定性地**锁定复杂度
    /// （计时断言在 CI 上不可靠，这里改为直接数扫描步数）。
    #[cfg(test)]
    scan_steps: usize,
}

impl SseFramer {
    pub fn new(max_buffer_bytes: usize, max_line_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            scan_from: 0,
            max_buffer_bytes,
            max_line_bytes,
            #[cfg(test)]
            scan_steps: 0,
        }
    }

    /// 测试用小上限：覆盖「无换行洪水 / 超长行」不必真灌 16MiB。
    #[cfg(test)]
    pub(super) fn with_limits(max_buffer_bytes: usize, max_line_bytes: usize) -> Self {
        Self::new(max_buffer_bytes, max_line_bytes)
    }

    /// 喂入一段字节，返回其中**已完整**的行（已去掉行尾 `\n` 与 `\r`）。
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>, SseFramingError> {
        // 上限检查放在消费**之后**：正常长流每行都被消费掉，buffer 始终很小，
        // 绝不会被误拦；只有「攒着消费不掉」（无换行洪水）才会触顶。
        self.buffer.extend_from_slice(bytes);
        let mut lines = Vec::new();
        while let Some(pos) = self.find_newline() {
            if pos > self.max_line_bytes {
                return Err(SseFramingError::LineOverflow {
                    limit: self.max_line_bytes,
                });
            }
            let mut raw: Vec<u8> = self.buffer.drain(..=pos).collect();
            // 已消费的前缀整体移出，未扫描位置回到新头部（该处从未被扫过）。
            debug_assert_eq!(self.scan_from, pos);
            self.scan_from = 0;
            raw.pop(); // 去掉 '\n'
            let text = std::str::from_utf8(&raw).map_err(|error| SseFramingError::InvalidUtf8 {
                valid_up_to: error.valid_up_to(),
            })?;
            lines.push(text.trim_end_matches('\r').to_string());
        }
        if self.buffer.len() > self.max_line_bytes {
            // 没有换行可消费，但尾巴（即当前未闭合行）已经越界。
            return Err(SseFramingError::LineOverflow {
                limit: self.max_line_bytes,
            });
        }
        if self.buffer.len() > self.max_buffer_bytes {
            return Err(SseFramingError::BufferOverflow {
                limit: self.max_buffer_bytes,
            });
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

    fn find_newline(&mut self) -> Option<usize> {
        while self.scan_from < self.buffer.len() {
            self.tick();
            if self.buffer[self.scan_from] == b'\n' {
                return Some(self.scan_from);
            }
            self.scan_from += 1;
        }
        None
    }

    /// 测试期计数扫描步数；release/普通构建里是空函数，零开销。
    #[cfg(test)]
    #[inline]
    fn tick(&mut self) {
        self.scan_steps += 1;
    }

    #[cfg(not(test))]
    #[inline]
    fn tick(&mut self) {}
}
