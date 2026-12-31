//! 缺陷 2 的**实测**覆盖：分帧边界的 UTF-8 行为、非法字节、扫描复杂度。
//!
//! 结论（见下面每条用例的注释）：原实现「按 `\n` 切字节 + 整段 lossy」对
//! **跨 chunk 截断的多字节字符其实是安全的** —— 因为行只有出现 `\n` 才解码，
//! 而 `\n`(0x0A) 不可能是 UTF-8 后续字节，所以同一行内的多字节字符必然完整。
//! **真正的缺陷**是 provider 发了非法字节时 `from_utf8_lossy` 把 U+FFFD
//! 静默写进历史，以及每 chunk 从 buffer 头部重扫换行的 O(n²)。
use super::*;

/// 事件行（模拟 provider 发的 `data:` 行）。
fn event(i: usize) -> Vec<u8> {
    format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"tok{i}\"}}}}]}}\n\n").into_bytes()
}

#[test]
fn chunk_cut_inside_multibyte_char_is_not_mangled() {
    // 「你」= E4 BD A0。第一个 chunk 只给前 2 个字节，第二个补后 1 字节 + 换行。
    // 原实现**同样**不会在这里产出 U+FFFD（行没 `\n` 就不解码）——
    // 这条用例锁定「修复没有把安全行为改坏」，也证明原描述的破坏源不成立。
    let mut framer = SseFramer::new(1 << 20, 1 << 20);
    let line = b"data: {\"\xe4\xbd\xa0\xe5\xa5\xbd\xe4\xb8\x96\xe7\x95\x8c\"}\n".to_vec();
    let needle: &[u8] = "\u{4F60}".as_bytes(); // 「你」
    let cut = line
        .windows(needle.len())
        .position(|window| window == needle)
        .expect("用例前提：行内含「你」")
        + 2; // 在「你」的中间切开
    assert!(!line[..cut].ends_with(b"\n"));

    let first = framer.push(&line[..cut]).expect("半截行不该解码、不该报错");
    assert!(first.is_empty(), "未闭合的行不能被吐出：{first:?}");
    let second = framer.push(&line[cut..]).expect("补全后必须可解码");
    assert_eq!(second.len(), 1);
    assert_eq!(second[0], "data: {\"你好世界\"}");
    // 关键：不得出现 U+FFFD
    assert!(
        !second[0].contains('\u{FFFD}'),
        "跨 chunk 的多字节字符绝不该被替换成 U+FFFD"
    );
    assert_eq!(framer.pending_len(), 0);
}

#[test]
fn chunk_cut_exactly_at_line_boundary_works() {
    // 在 `\n` 之前/之后切开：`\n` 是单字节，不存在「中间切」。
    // 「恰好落在行边界」= 第一个 chunk **含完整首行**（到第二个 `\n` 为止）：
    // 首行 + 其后那个空行各作为一行返回（共 2 行），第二行起的数据留待下推。
    // 2026-11-09 收尾：此处原写 `a.len() - 1`（落在首行**终止符上**），
    // 按「每个 `\n` 终止一行」的契约只会返回 1 行——与已验收的
    // `chunk_cut_inside_multibyte_char_is_not_mangled`（同构 chunk 返回 1 行）
    // 自相矛盾，属 fixture 笔误而非实现 off-by-one。
    let mut framer = SseFramer::new(1 << 20, 1 << 20);
    let a = event(1);
    let b = event(2);
    let mut all = a.clone();
    all.extend_from_slice(&b);
    let mid = a.len(); // 恰好在 `\n\n` 之后切开：行边界
    let lines = framer.push(&all[..mid]).unwrap();
    assert_eq!(lines.len(), 2, "空行也作为行返回：{lines:?}");
    assert!(
        all[mid..].starts_with(b"data:"),
        "用例前提：剩余部分是新的一行"
    );
    let rest = framer.push(&all[mid..]).unwrap();
    assert!(!rest.is_empty());
}

#[test]
fn invalid_utf8_bytes_terminate_the_stream_instead_of_lossy_replacement() {
    // 真正的破坏源：provider 自己发非法字节（GBK 之类非 UTF-8 编码）。
    // 此前 `from_utf8_lossy` 把 U+FFFD 静默塞进对话历史；现在明确报错终止。
    let mut framer = SseFramer::new(1 << 20, 1 << 20);
    // 0xE4 0x60 0x41：E4 声称是三字节序列首字节，后跟非法续字节 → 整行非法
    let bad = b"data: \xE4\x60\x41\n";
    let error = framer
        .push(bad)
        .expect_err("非法 UTF-8 行必须报错，不能 lossy 出 U+FFFD");
    assert!(
        matches!(error, SseFramingError::InvalidUtf8 { valid_up_to: 6 }),
        "实际={error:?}"
    );
    // 错误信息里不得携带被污染的文本来污染历史
    assert!(!error.describe().contains('\u{FFFD}'));
}

#[test]
fn crlf_line_endings_are_stripped() {
    let mut framer = SseFramer::new(1 << 20, 1 << 20);
    let lines = framer.push(b"data: {\"a\":1}\r\n\r\n").unwrap();
    assert_eq!(lines[0], "data: {\"a\":1}");
    assert!(!lines[0].contains('\r'));
}

#[test]
fn multibyte_chinese_across_many_tiny_chunks_survives() {
    // 逐字节喂一整条中文 SSE 行：任何一次 push 都不该报错或产出 U+FFFD。
    let payload =
        "data: {\"choices\":[{\"delta\":{\"content\":\"你好，世界！流式中文测试。\"}}]}\n\n"
            .as_bytes();
    let mut framer = SseFramer::new(1 << 20, 1 << 20);
    let mut collected = String::new();
    for byte in payload {
        for line in framer.push(std::slice::from_ref(byte)).unwrap() {
            collected.push_str(&line);
        }
    }
    assert!(
        collected.contains("你好，世界！流式中文测试。"),
        "{collected}"
    );
    assert!(!collected.contains('\u{FFFD}'));
}

#[test]
fn line_overflow_is_reported_instead_of_bloating_forever() {
    // 缺陷 4：单行（无换行）越界 → LineOverflow，不是内存吃满。
    let mut framer = SseFramer::with_limits(64, 32);
    let long = vec![b'a'; 200];
    let error = framer.push(&long).expect_err("不含换行的超长行必须触顶");
    assert!(
        matches!(error, SseFramingError::LineOverflow { limit: 32 }),
        "{error:?}"
    );
}

#[test]
fn buffer_overflow_is_reported_for_newline_free_flood() {
    // 缺陷 4：provider 狂发不含 `\n` 的数据 → 越界报错（分帧器不死循环）。
    let mut framer = SseFramer::with_limits(128, 1 << 20);
    let mut pushed = 0usize;
    let mut error = None;
    for _ in 0..64 {
        let item = framer.push(&[b'x'; 8]);
        pushed += 8;
        if let Err(e) = item {
            error = Some(e);
            break;
        }
    }
    assert_eq!(
        error,
        Some(SseFramingError::BufferOverflow { limit: 128 }),
        "在第 {pushed} 字节才触顶"
    );
}

#[test]
fn normal_long_stream_never_triggers_the_limits() {
    // 正常长流（每 chunk 都带换行）绝不能被上限误拦。
    let mut framer = SseFramer::with_limits(256, 128);
    let mut lines_total = 0usize;
    for i in 0..200 {
        let chunk = event(i);
        assert!(chunk.len() < 128, "用例前提：单行小于上限");
        lines_total += framer
            .push(&chunk)
            .unwrap_or_else(|e| panic!("第 {i} 行被误拦: {e:?}"))
            .len();
    }
    assert!(lines_total >= 200, "分帧出来的行数：{lines_total}");
}

/// 原实现的分帧（逐字复刻 2026-11-09 之前的 client.rs:1277-1284）：
/// 按字节找 `\n`，然后**整段** `String::from_utf8_lossy`。
/// 保留在此只为 A/B 实测「缺陷 2 的破坏源到底是什么」。
fn legacy_frame(chunks: &[&[u8]]) -> (Vec<String>, usize) {
    let mut buffer: Vec<u8> = Vec::new();
    let mut out = Vec::new();
    let mut scans = 0usize;
    for chunk in chunks {
        buffer.extend_from_slice(chunk);
        loop {
            let mut pos = None;
            for (index, byte) in buffer.iter().enumerate() {
                scans += 1; // 从头重扫：这正是 O(n²) 的出处
                if *byte == b'\n' {
                    pos = Some(index);
                    break;
                }
            }
            let Some(at) = pos else { break };
            out.push(
                String::from_utf8_lossy(&buffer[..at])
                    .trim_end_matches('\r')
                    .to_string(),
            );
            buffer.drain(..=at);
        }
    }
    (out, scans)
}

#[test]
fn ab_measured_where_legacy_lossy_actually_breaks() {
    // 场景 A：chunk 在汉字中间截断（原描述认定的破坏源）
    let you = "\u{4F60}".as_bytes().to_vec(); // E4 BD A0
    assert_eq!(you, vec![0xE4, 0xBD, 0xA0]);
    let payload = "data: {\"content\":\"你好世界\"}\n\n".as_bytes();
    let cut = payload
        .windows(3)
        .position(|w| w == &you[..])
        .expect("前提")
        + 2; // 「你」的第 2 字节后切开
    let legacy_a = legacy_frame(&[&payload[..cut], &payload[cut..]]).0;
    let mut framer = SseFramer::new(1 << 20, 1 << 20);
    let mut new_a = framer.push(&payload[..cut]).unwrap();
    new_a.extend(framer.push(&payload[cut..]).unwrap());
    // 实测结论：两者都**没有** U+FFFD —— 原描述的破坏源不成立。
    assert!(
        !legacy_a.concat().contains('\u{FFFD}'),
        "预期落空：原实现竟在场景 A 产生了 U+FFFD → {:?}",
        legacy_a.concat()
    );
    assert_eq!(legacy_a, new_a, "场景 A 上新旧实现必须等价");

    // 场景 B：provider 真发了非法字节（这才是**实测出来的**破坏源）
    let bad = b"data: {\"content\":\"\xE4\x60\x41\"}\n";
    let legacy_b = legacy_frame(&[bad]).0;
    assert!(
        legacy_b.concat().contains('\u{FFFD}'),
        "原实现在非法字节上静默产出 U+FFFD 污染历史：{:?}",
        legacy_b.concat()
    );
    let err = framer
        .push(bad)
        .expect_err("新实现必须在非法字节上明确终止");
    assert!(
        matches!(err, SseFramingError::InvalidUtf8 { .. }),
        "{err:?}"
    );

    // 场景 C：扫描复杂度对比（同样 64KB 无换行洪水，分 128 个 chunk）
    let flood = vec![b'k'; 512];
    let (_, legacy_scans) = legacy_frame(&vec![flood.as_slice(); 128]);
    let mut linear = SseFramer::with_limits(1 << 20, 1 << 20);
    for _ in 0..128 {
        let _ = linear.push(&flood);
    }
    assert!(
        linear.scan_steps() < legacy_scans / 50,
        "游标推进应把扫描量降几个数量级：new={} legacy={legacy_scans}",
        linear.scan_steps()
    );
}

#[test]
fn newline_scan_is_linear_not_quadratic() {
    // 缺陷 2(b)：此前每个 chunk 都 `buffer.iter().position()` 从头重扫，
    // 无换行的长 buffer 是 O(n²)。游标推进后总扫描步数应与总字节数同阶。
    let total_bytes = 256 * 1024; // 几百 KB，CI 无压力
    let chunk_len = 1024;
    let mut framer = SseFramer::with_limits(total_bytes + chunk_len, total_bytes + chunk_len);
    // 全部无换行：每次 push 都必须走完整段新增字节且不回扫。
    let mut pushed = 0usize;
    let mut error = None;
    for _ in 0..total_bytes / chunk_len {
        if let Err(e) = framer.push(&vec![b'y'; chunk_len]) {
            error = Some(e);
            break;
        }
        pushed += chunk_len;
    }
    assert!(error.is_none(), "上限内不该报错: {error:?}");
    // 线性扫描 ⇒ 每字节至多扫一次；若退化成 O(n²)，步数会是 ~n²/(2·chunk)。
    assert_eq!(
        framer.scan_steps(),
        pushed,
        "扫描步数应恰等于喂入字节数（线性）；二次方会大两个数量级"
    );

    // 再验证带换行的正常流同样不回扫：10 万字节、每行 20 字节。
    let mut ok_framer = SseFramer::with_limits(1 << 20, 1 << 20);
    let mut fed = 0usize;
    for i in 0..5_000 {
        let chunk = event(i);
        fed += chunk.len();
        ok_framer.push(&chunk).unwrap();
    }
    assert!(
        ok_framer.scan_steps() <= fed,
        "带换行的流每字节至多扫一次：steps={} bytes={fed}",
        ok_framer.scan_steps()
    );
}

#[test]
fn one_large_chunk_does_not_shift_or_copy_every_line_into_pending_buffer() {
    let complete = "data: 内容\r\n".repeat(5_000);
    let mut framer = SseFramer::new(64, 64);
    let chunk = format!("{complete}尾");
    let lines = framer.push(chunk.as_bytes()).unwrap();
    assert_eq!(lines.len(), 5_000);
    assert!(lines.iter().all(|line| line == "data: 内容"));
    assert_eq!(framer.copied_bytes(), "尾".len());
    assert_eq!(framer.scan_steps(), chunk.len());
    assert_eq!(framer.push("巴\n".as_bytes()).unwrap(), ["尾巴"]);
    assert_eq!(framer.copied_bytes(), "尾巴".len());
    assert_eq!(framer.pending_len(), 0);
}

#[test]
fn oversized_partial_line_is_rejected_before_copying_it() {
    let mut framer = SseFramer::new(64, 128);
    framer.push(b"prefix").unwrap();
    assert!(matches!(
        framer.push(&[b'x'; 60]),
        Err(SseFramingError::BufferOverflow { limit: 64 })
    ));
    assert_eq!(framer.copied_bytes(), 6);
    assert_eq!(framer.pending_len(), 6);
}
