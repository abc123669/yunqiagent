//! 图片进模型前的那点公共活：base64、`data:` URL、以及「太大」怎么说人话。
//!
//! ## 为什么单独一个模块
//!
//! 图链是跨渠道的：Telegram 挑最大那一档取下来，飞书按 `image_key` 下载，
//! 两者最后都要变成同一种东西——`data:<mime>;base64,…` 交给
//! [`crate::api::ChatHandler::chat_with_images`]。这几行放在任何一个渠道模块里，
//! 另一个渠道就得反过来依赖它（飞书依赖 Telegram 只是历史顺序，不是设计）。
//! 所以编码与话术上收到这里，渠道模块只负责「怎么把字节取回来」。
//!
//! ## 不引依赖
//!
//! 整个图链只需要标准 base64（RFC 4648，带 `=` 填充）。二十行、可单测，
//! 比多一棵依赖树划算——而且这个仓库对依赖数量一向吝啬。

/// 单张图的上限（4 MiB）。
///
/// 两处渠道共用同一个数：模型侧的多模态接口对单图有自己的上限，4 MiB 的
/// base64 变成 ~5.3 MiB 的请求体，已经足够大；再往上只会让内存与延迟
/// 一起变差，而手机随手拍的照片压一下远小于这个数。
pub const MAX_IMAGE_BYTES: u64 = 4 * 1024 * 1024;

/// 组成模型能吃的 `data:` URL。
pub fn data_url(mime: &str, bytes: &[u8]) -> String {
    format!("data:{mime};base64,{}", base64_encode(bytes))
}

/// 标准 base64（RFC 4648，带 `=` 填充）。
pub fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// 「太大」的人话说明（带上限本身，别让人猜）。
pub fn too_big(what: &str, bytes: u64, limit: u64) -> String {
    format!(
        "这{what} {:.1} MB，超过我这边 {:.0} MB 的上限",
        bytes as f64 / (1024.0 * 1024.0),
        limit as f64 / (1024.0 * 1024.0)
    )
}

/// 按 HTTP `Content-Type` 认图片类型（飞书直接给类型头）。
///
/// 只认四种模型真吃得下的形态；认不出（包括空、`application/octet-stream`）
/// 一律当 jpeg——按经验那多半是张压过的照片，而瞎猜一个 `image/heic`
/// 只会让模型侧 400，对面还以为图没发出去。
pub fn image_mime(content_type: Option<&str>) -> &'static str {
    let value = content_type.unwrap_or("").to_ascii_lowercase();
    let base = value.split(';').next().unwrap_or("").trim().to_string();
    match base.as_str() {
        "image/png" => "image/png",
        "image/webp" => "image/webp",
        "image/gif" => "image/gif",
        _ => "image/jpeg",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_reference_vectors() {
        // RFC 4648 的示例向量。
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        // 高位字节不能因为符号扩展出错（0xFF / 0x80）。
        assert_eq!(base64_encode(&[0xFF]), "/w==");
        assert_eq!(base64_encode(&[0x80, 0x00]), "gAA=");
    }

    #[test]
    fn data_url_carries_the_mime() {
        assert_eq!(
            data_url("image/png", b"PNGDATA"),
            "data:image/png;base64,UE5HREFUQQ=="
        );
    }

    #[test]
    fn too_big_spells_out_both_numbers() {
        let line = too_big("张图", 5 * 1024 * 1024, MAX_IMAGE_BYTES);
        assert!(line.contains("5.0 MB"), "{line}");
        assert!(line.contains("4 MB"), "{line}");
    }

    #[test]
    fn image_mime_recognises_the_four_shapes() {
        assert_eq!(image_mime(Some("image/png")), "image/png");
        assert_eq!(image_mime(Some("image/jpeg")), "image/jpeg");
        assert_eq!(image_mime(Some("image/webp")), "image/webp");
        assert_eq!(image_mime(Some("image/gif")), "image/gif");
        // 带参数的类型头（飞书有时会带 charset）。
        assert_eq!(image_mime(Some("image/png; charset=binary")), "image/png");
        // 认不出的一律当 jpeg。
        assert_eq!(image_mime(None), "image/jpeg");
        assert_eq!(image_mime(Some("application/octet-stream")), "image/jpeg");
        assert_eq!(image_mime(Some("image/heic")), "image/jpeg");
    }
}
