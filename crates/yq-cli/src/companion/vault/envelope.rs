//! Portable, authenticated file envelope. No cleartext staging or command-line
//! passphrase. Create-new only; key bytes must be kept separately by the owner.
use anyhow::{Context, Result, ensure};
use ring::{
    aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::Path,
};
use zeroize::Zeroizing;

const MAGIC: &[u8] = b"YQ-CAPSULE\x01";
const MAX: u64 = 128 * 1024 * 1024;

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("无法生成随机数"))?;
    Ok(bytes)
}

fn create(path: &Path, parts: &[&[u8]]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options.open(path).context("请提供尚不存在的输出文件")?;
    for p in parts {
        f.write_all(p)?;
    }
    f.sync_all()?;
    Ok(())
}

fn read(path: &Path, max: u64, private: bool) -> Result<Zeroizing<Vec<u8>>> {
    ensure!(
        path.symlink_metadata()?.is_file(),
        "请使用普通文件，不能是链接"
    );
    let f = File::open(path)?;
    let meta = f.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= max,
        "文件类型或大小不合要求"
    );
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "密钥文件须仅本人可读，请检查权限"
        );
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut bytes = Zeroizing::new(Vec::new());
    f.take(max + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= max, "文件过大");
    Ok(bytes)
}

pub(super) fn generate(path: &Path) -> Result<()> {
    let bytes = Zeroizing::new(random::<32>()?);
    create(path, &[&bytes[..]])
}

fn key(path: &Path) -> Result<LessSafeKey> {
    let bytes = read(path, 32, true)?;
    Ok(LessSafeKey::new(
        UnboundKey::new(&CHACHA20_POLY1305, &bytes)
            .map_err(|_| anyhow::anyhow!("无效的密钥文件"))?,
    ))
}

pub(super) fn seal(path: &Path, keypath: &Path, snapshot: &super::Snapshot) -> Result<()> {
    let mut data = Zeroizing::new(serde_json::to_vec(snapshot)?);
    ensure!(
        data.len() + MAGIC.len() + 12 + 16 <= MAX as usize,
        "快照超过 128 MiB，请改用离线全库备份"
    );
    let nonce = random::<12>()?;
    key(keypath)?
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(MAGIC),
            &mut *data,
        )
        .map_err(|_| anyhow::anyhow!("加密失败"))?;
    create(path, &[MAGIC, &nonce, &data])
}

pub(super) fn open(path: &Path, keypath: &Path) -> Result<(super::Snapshot, String)> {
    let mut bytes = read(path, MAX, false)?;
    ensure!(
        bytes.starts_with(MAGIC) && bytes.len() >= MAGIC.len() + 28,
        "不支持的手帐格式"
    );
    let fingerprint = super::fingerprint(&bytes);
    let raw = &mut bytes[MAGIC.len()..];
    let (n, ciphertext) = raw.split_at_mut(12);
    let nonce = Nonce::try_assume_unique_for_key(n).map_err(|_| anyhow::anyhow!("无效的文件头"))?;
    let plain = key(keypath)?
        .open_in_place(nonce, Aad::from(MAGIC), ciphertext)
        .map_err(|_| anyhow::anyhow!("验证失败：密钥不匹配或文件有变化"))?;
    let snapshot: super::Snapshot =
        serde_json::from_slice(plain).map_err(|_| anyhow::anyhow!("手帐数据格式不完整"))?;
    snapshot.check()?;
    Ok((snapshot, fingerprint))
}
