use std::{
    borrow::Cow,
    io::{self, Read},
};

use anyhow::{Context, Result, bail, ensure};
use flate2::read::ZlibDecoder;
use zstd::zstd_safe::{self, DCtx, InBuffer, OutBuffer, ResetDirective};

pub(in crate::store) const BODY_CODEC_RAW: u8 = 0;
pub(in crate::store) const BODY_CODEC_ZLIB: u8 = 1;
pub(in crate::store) const BODY_CODEC_ZSTD: u8 = 2;

#[derive(Debug)]
pub(in crate::store) struct BodyTooLarge {
    pub label: &'static str,
    pub max_bytes: usize,
}

impl std::fmt::Display for BodyTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}超过 {} 字节限额", self.label, self.max_bytes)
    }
}

impl std::error::Error for BodyTooLarge {}

const MIN_COMPRESS_BYTES: usize = 64;
const ZSTD_LEVEL: i32 = 3;
const STREAM_CHUNK: usize = 16 * 1024;

pub(in crate::store) fn encode_message_body(raw: &[u8]) -> Result<(u8, Cow<'_, [u8]>)> {
    if raw.len() < MIN_COMPRESS_BYTES {
        return Ok((BODY_CODEC_RAW, Cow::Borrowed(raw)));
    }
    let compressed = zstd::bulk::compress(raw, ZSTD_LEVEL).context("压缩消息正文失败")?;
    if compressed.len() < raw.len() {
        Ok((BODY_CODEC_ZSTD, Cow::Owned(compressed)))
    } else {
        Ok((BODY_CODEC_RAW, Cow::Borrowed(raw)))
    }
}

pub(in crate::store) fn encode_zstd(raw: &[u8]) -> Result<Vec<u8>> {
    zstd::bulk::compress(raw, ZSTD_LEVEL).context("zstd 压缩数据失败")
}

pub(in crate::store) fn decode_zstd_bounded(
    stored: &[u8],
    max_bytes: usize,
    label: &'static str,
) -> Result<Vec<u8>> {
    let mut decoder = ReusableBodyDecoder::new();
    let mut out = Vec::new();
    if let Some(fcs) = zstd_frame_content_size(stored) {
        if fcs > max_bytes as u64 {
            return Err(BodyTooLarge { label, max_bytes }.into());
        }
        let reserve_cap = stored.len().saturating_mul(8).max(64 * 1024);
        out.reserve((fcs as usize).min(reserve_cap));
    }
    decoder.stream_zstd_count_with_label(stored, max_bytes, label, Some((max_bytes, &mut out)))?;
    Ok(out)
}

fn decode_zlib_bounded(stored: &[u8], max_bytes: usize, label: &'static str) -> Result<Vec<u8>> {
    let mut decoder = ZlibDecoder::new(stored);
    let mut out = Vec::new();
    let mut buf = [0u8; STREAM_CHUNK];
    loop {
        let space = STREAM_CHUNK.min(max_bytes.saturating_sub(out.len()).saturating_add(1));
        let n = match decoder.read(&mut buf[..space]) {
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err).with_context(|| format!("{label} zlib 解压失败")),
        };
        if n == 0 {
            break;
        }
        if n > max_bytes.saturating_sub(out.len()) {
            return Err(BodyTooLarge { label, max_bytes }.into());
        }
        out.extend_from_slice(&buf[..n]);
    }
    ensure!(
        decoder.total_in() == stored.len() as u64,
        "{label} zlib 压缩流截断或含尾随数据"
    );
    Ok(out)
}

pub(in crate::store) fn decode_message_body(
    codec: u8,
    stored: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>> {
    match codec {
        BODY_CODEC_RAW => {
            if stored.len() > max_bytes {
                return Err(BodyTooLarge {
                    label: "消息正文",
                    max_bytes,
                }
                .into());
            }
            Ok(stored.to_vec())
        }
        BODY_CODEC_ZLIB => decode_zlib_bounded(stored, max_bytes, "消息正文"),
        BODY_CODEC_ZSTD => decode_zstd_bounded(stored, max_bytes, "消息正文"),
        _ => bail!("不支持的消息正文压缩编码 {codec}"),
    }
}

pub(in crate::store) fn decoded_message_body_len(
    codec: u8,
    stored: &[u8],
    max_bytes: usize,
) -> Result<usize> {
    match codec {
        BODY_CODEC_RAW => {
            if stored.len() > max_bytes {
                return Err(BodyTooLarge {
                    label: "消息正文",
                    max_bytes,
                }
                .into());
            }
            Ok(stored.len())
        }
        BODY_CODEC_ZLIB => {
            let mut decoder = ZlibDecoder::new(stored);
            let total = count_decoded_bytes(&mut decoder, max_bytes, "消息正文 zlib")?;
            ensure!(
                decoder.total_in() == stored.len() as u64,
                "消息正文 zlib 压缩流截断或含尾随数据"
            );
            Ok(total)
        }
        BODY_CODEC_ZSTD => {
            let mut decoder = ReusableBodyDecoder::new();
            decoder.stream_zstd_count(stored, max_bytes, None)
        }
        _ => bail!("不支持的消息正文压缩编码 {codec}"),
    }
}

fn count_decoded_bytes(
    reader: &mut impl Read,
    max_bytes: usize,
    label: &'static str,
) -> Result<usize> {
    let mut total = 0usize;
    let mut buf = [0u8; STREAM_CHUNK];
    loop {
        let space = STREAM_CHUNK.min(max_bytes.saturating_sub(total).saturating_add(1));
        let n = match reader.read(&mut buf[..space]) {
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err).with_context(|| format!("{label}解压长度校验失败")),
        };
        if n == 0 {
            return Ok(total);
        }
        if n > max_bytes.saturating_sub(total) {
            return Err(BodyTooLarge { label, max_bytes }.into());
        }
        total += n;
    }
}

pub(in crate::store) fn zstd_frame_content_size(stored: &[u8]) -> Option<u64> {
    zstd_safe::get_frame_content_size(stored).ok().flatten()
}

pub(in crate::store) struct ReusableBodyDecoder {
    dctx: DCtx<'static>,
}

impl ReusableBodyDecoder {
    pub(in crate::store) fn new() -> Self {
        Self {
            dctx: DCtx::create(),
        }
    }

    pub(in crate::store) fn check_decoded_len(
        &mut self,
        codec: u8,
        stored: &[u8],
        max_bytes: usize,
    ) -> Result<usize> {
        match codec {
            BODY_CODEC_RAW => {
                if stored.len() > max_bytes {
                    return Err(BodyTooLarge {
                        label: "消息正文",
                        max_bytes,
                    }
                    .into());
                }
                Ok(stored.len())
            }
            BODY_CODEC_ZSTD => {
                if let Some(fcs) = zstd_frame_content_size(stored) {
                    if fcs > max_bytes as u64 {
                        return Err(BodyTooLarge {
                            label: "消息正文 zstd",
                            max_bytes,
                        }
                        .into());
                    }
                    if fcs > 0
                        && zstd_safe::find_frame_compressed_size(stored) == Ok(stored.len())
                    {
                        return Ok(fcs as usize);
                    }
                }
                self.stream_zstd_count(stored, max_bytes, None)
            }
            BODY_CODEC_ZLIB => decoded_message_body_len(codec, stored, max_bytes),
            _ => bail!("不支持的消息正文压缩编码 {codec}"),
        }
    }

    pub(in crate::store) fn decode_prefix_and_check_len(
        &mut self,
        codec: u8,
        stored: &[u8],
        max_prefix: usize,
        max_total: usize,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        out.clear();
        match codec {
            BODY_CODEC_RAW => {
                if stored.len() > max_total {
                    return Err(BodyTooLarge {
                        label: "消息正文",
                        max_bytes: max_total,
                    }
                    .into());
                }
                out.extend_from_slice(&stored[..stored.len().min(max_prefix)]);
                Ok(())
            }
            BODY_CODEC_ZSTD => {
                if let Some(fcs) = zstd_frame_content_size(stored) {
                    if fcs > max_total as u64 {
                        return Err(BodyTooLarge {
                            label: "消息正文 zstd",
                            max_bytes: max_total,
                        }
                        .into());
                    }
                    if fcs > 0
                        && zstd_safe::find_frame_compressed_size(stored) == Ok(stored.len())
                    {
                        if max_prefix == 0 {
                            return Ok(());
                        }
                        return self.stream_zstd_prefix(stored, max_prefix, out);
                    }
                }
                self.stream_zstd_count(stored, max_total, Some((max_prefix, out)))?;
                Ok(())
            }
            BODY_CODEC_ZLIB => {
                let mut decoder = ZlibDecoder::new(stored);
                let mut total = 0usize;
                let mut buf = [0u8; STREAM_CHUNK];
                loop {
                    let space = STREAM_CHUNK.min(max_total.saturating_sub(total).saturating_add(1));
                    let n = match decoder.read(&mut buf[..space]) {
                        Ok(n) => n,
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(err) => return Err(err).context("消息正文 zlib 解压失败"),
                    };
                    if n == 0 {
                        break;
                    }
                    if n > max_total.saturating_sub(total) {
                        return Err(BodyTooLarge {
                            label: "消息正文 zlib",
                            max_bytes: max_total,
                        }
                        .into());
                    }
                    if out.len() < max_prefix {
                        let take = (max_prefix - out.len()).min(n);
                        out.extend_from_slice(&buf[..take]);
                    }
                    total += n;
                }
                ensure!(
                    decoder.total_in() == stored.len() as u64,
                    "消息正文 zlib 压缩流截断或含尾随数据"
                );
                Ok(())
            }
            _ => bail!("不支持的消息正文压缩编码 {codec}"),
        }
    }

    pub(in crate::store) fn decode_full_into(
        &mut self,
        codec: u8,
        stored: &[u8],
        max_bytes: usize,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        out.clear();
        match codec {
            BODY_CODEC_RAW => {
                if stored.len() > max_bytes {
                    return Err(BodyTooLarge {
                        label: "消息正文",
                        max_bytes,
                    }
                    .into());
                }
                out.extend_from_slice(stored);
                Ok(())
            }
            BODY_CODEC_ZSTD => {
                if let Some(fcs) = zstd_frame_content_size(stored) {
                    if fcs > max_bytes as u64 {
                        return Err(BodyTooLarge {
                            label: "消息正文 zstd",
                            max_bytes,
                        }
                        .into());
                    }
                    let reserve_cap = stored.len().saturating_mul(8).max(64 * 1024);
                    out.reserve((fcs as usize).min(reserve_cap));
                }
                self.stream_zstd_count(stored, max_bytes, Some((max_bytes, out)))?;
                Ok(())
            }
            BODY_CODEC_ZLIB => {
                let decoded = decode_zlib_bounded(stored, max_bytes, "消息正文")?;
                out.extend_from_slice(&decoded);
                Ok(())
            }
            _ => bail!("不支持的消息正文压缩编码 {codec}"),
        }
    }

    pub(in crate::store) fn decode_to_vec(
        &mut self,
        codec: u8,
        stored: &[u8],
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.decode_full_into(codec, stored, max_bytes, &mut out)?;
        Ok(out)
    }

    fn stream_zstd_prefix(
        &mut self,
        stored: &[u8],
        max_prefix: usize,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        self.dctx
            .reset(ResetDirective::SessionOnly)
            .map_err(|code| anyhow::anyhow!("消息正文 zstd 重置失败: {code}"))?;
        let mut in_buf = InBuffer::around(stored);
        let mut chunk = [0u8; 256];
        while out.len() < max_prefix {
            let want = (max_prefix - out.len()).min(chunk.len());
            let mut out_buf = OutBuffer::around(&mut chunk[..want]);
            let prev_in = in_buf.pos();
            let ret = self
                .dctx
                .decompress_stream(&mut out_buf, &mut in_buf)
                .map_err(|code| anyhow::anyhow!("消息正文 zstd 解压失败: {code}"))?;
            let produced = out_buf.pos();
            if produced > 0 {
                out.extend_from_slice(&chunk[..produced]);
            }
            if ret == 0 {
                break;
            }
            if produced == 0 && in_buf.pos() == prev_in {
                bail!("消息正文 zstd 压缩流截断");
            }
        }
        Ok(())
    }

    fn stream_zstd_count(
        &mut self,
        stored: &[u8],
        max_bytes: usize,
        prefix_out: Option<(usize, &mut Vec<u8>)>,
    ) -> Result<usize> {
        self.stream_zstd_count_with_label(stored, max_bytes, "消息正文 zstd", prefix_out)
    }

    fn stream_zstd_count_with_label(
        &mut self,
        stored: &[u8],
        max_bytes: usize,
        label: &'static str,
        mut prefix_out: Option<(usize, &mut Vec<u8>)>,
    ) -> Result<usize> {
        self.dctx
            .reset(ResetDirective::SessionOnly)
            .map_err(|code| anyhow::anyhow!("{label} zstd 重置失败: {code}"))?;
        let mut in_buf = InBuffer::around(stored);
        let mut chunk = [0u8; STREAM_CHUNK];
        let mut total = 0usize;
        loop {
            let space = STREAM_CHUNK.min(max_bytes.saturating_sub(total).saturating_add(1));
            let mut out_buf = OutBuffer::around(&mut chunk[..space]);
            let prev_in = in_buf.pos();
            let ret = self
                .dctx
                .decompress_stream(&mut out_buf, &mut in_buf)
                .map_err(|code| anyhow::anyhow!("{label} zstd 解压失败: {code}"))?;
            let produced = out_buf.pos();
            if produced > 0 {
                if produced > max_bytes.saturating_sub(total) {
                    return Err(BodyTooLarge { label, max_bytes }.into());
                }
                if let Some((limit, out)) = prefix_out.as_mut()
                    && out.len() < *limit
                {
                    let take = (*limit - out.len()).min(produced);
                    out.extend_from_slice(&chunk[..take]);
                }
                total += produced;
            }
            if ret == 0 {
                ensure!(in_buf.pos() == stored.len(), "{label} zstd 压缩流含尾随数据");
                return Ok(total);
            }
            if produced == 0 && in_buf.pos() == prev_in {
                bail!("{label} zstd 压缩流截断");
            }
        }
    }
}
