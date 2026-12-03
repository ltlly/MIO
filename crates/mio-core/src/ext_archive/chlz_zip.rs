//! Bounded, zero-dependency ZIP archive reader for `.chlz` session archives.
//!
//! Supports ZIP32 and ZIP64, Stored (method 0) and Deflate (method 8), CRC-32 verification,
//! lazy random-access entry extraction via the Central Directory, and strict path/symlink
//! hygiene (rejects path traversal, absolute paths, NUL bytes, and Unix symlinks).

use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use flate2::read::DeflateDecoder;

pub(crate) const ZIP_LOCAL_MAGIC: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];
const ZIP_CD_SIG: u32 = 0x0201_4b50;
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_EOCD64_LOC_SIG: u32 = 0x0706_4b50;
const ZIP_EOCD64_SIG: u32 = 0x0606_4b50;
const ZIP_LOCAL_SIG: u32 = 0x0403_4b50;

pub(crate) const MAX_CHLZ_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_CHLZ_ENTRIES: usize = 200_000;
const MAX_CHLZ_CD_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EOCD_SCAN_BYTES: u64 = 65_535 + 22 + 20;

#[derive(Clone, Debug)]
pub(crate) struct ZipEntryInfo {
    pub name: String,
    pub compression_method: u16,
    pub crc32: u32,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub local_header_offset: u64,
    pub is_dir: bool,
}

pub(crate) struct ChlzZipReader {
    file: File,
    file_size: u64,
    entries: HashMap<String, ZipEntryInfo>,
    order: Vec<String>,
}

fn open_regular_readonly(path: &Path) -> Result<(File, u64)> {
    let meta = fs::symlink_metadata(path).context("无法读取 .chlz 归档元数据")?;
    ensure!(
        meta.file_type().is_file() && !meta.file_type().is_symlink(),
        ".chlz 归档必须是普通文件"
    );
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = opts.open(path).context("无法只读打开 .chlz 归档")?;
    let fmeta = file.metadata().context("无法读取已打开的 .chlz 文件元数据")?;
    ensure!(fmeta.is_file(), ".chlz 归档必须是普通文件");
    let file_size = fmeta.len();
    ensure!(
        file_size <= MAX_CHLZ_FILE_BYTES,
        ".chlz 归档体积超过 2 GiB 限额"
    );
    Ok((file, file_size))
}

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16> {
    let slice = buf
        .get(off..off + 2)
        .context("ZIP 结构截断（u16）")?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32> {
    let slice = buf
        .get(off..off + 4)
        .context("ZIP 结构截断（u32）")?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(buf: &[u8], off: usize) -> Result<u64> {
    let slice = buf
        .get(off..off + 8)
        .context("ZIP 结构截断（u64）")?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

pub(crate) fn validate_zip_entry_name(raw: &str) -> Result<String> {
    ensure!(!raw.is_empty() && raw.len() <= 4096, "ZIP 条目名称长度无效");
    ensure!(
        !raw.bytes().any(|b| b == 0) && !raw.contains('\\'),
        "ZIP 条目名称包含非法字符"
    );
    ensure!(
        !raw.starts_with('/') && !raw.starts_with(".."),
        "ZIP 条目包含绝对路径或路径穿越"
    );
    for segment in raw.split('/') {
        ensure!(
            segment != ".." && !segment.contains(':'),
            "ZIP 条目包含非法路径段"
        );
    }
    Ok(raw.to_owned())
}

pub(crate) fn parse_meta_entry_index(name: &str) -> Option<(String, u64)> {
    let (prefix, file_name) = match name.rsplit_once('/') {
        Some((dir, base)) => (format!("{dir}/"), base),
        None => (String::new(), name),
    };
    let stem = file_name.strip_suffix("-meta.json")?;
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let idx = stem.parse::<u64>().ok()?;
    Some((prefix, idx))
}

fn locate_central_directory(file: &mut File, file_size: u64) -> Result<(u64, u64, usize)> {
    ensure!(file_size >= 22, "文件过短，不是有效的 ZIP 归档");
    let scan_len = file_size.min(MAX_EOCD_SCAN_BYTES) as usize;
    let scan_start = file_size - scan_len as u64;
    file.seek(SeekFrom::Start(scan_start))?;
    let mut tail = vec![0u8; scan_len];
    file.read_exact(&mut tail)?;

    let mut eocd_rel = None;
    if scan_len >= 22 {
        for pos in (0..=scan_len - 22).rev() {
            if read_u32_le(&tail, pos)? == ZIP_EOCD_SIG {
                let comment_len = read_u16_le(&tail, pos + 20)? as usize;
                if pos + 22 + comment_len == scan_len {
                    eocd_rel = Some(pos);
                    break;
                }
            }
        }
    }
    let eocd_pos = eocd_rel.context("ZIP 归档缺少中央目录结尾记录（EOCD）")?;
    let eocd_disk_offset = scan_start + eocd_pos as u64;

    let disk_no = read_u16_le(&tail, eocd_pos + 4)?;
    let cd_disk_no = read_u16_le(&tail, eocd_pos + 6)?;
    let entries_raw = read_u16_le(&tail, eocd_pos + 10)?;
    let cd_size_raw = read_u32_le(&tail, eocd_pos + 12)?;
    let cd_offset_raw = read_u32_le(&tail, eocd_pos + 16)?;

    let needs_zip64 = disk_no == u16::MAX
        || cd_disk_no == u16::MAX
        || entries_raw == u16::MAX
        || cd_size_raw == u32::MAX
        || cd_offset_raw == u32::MAX;

    if needs_zip64 || (eocd_pos >= 20 && read_u32_le(&tail, eocd_pos - 20)? == ZIP_EOCD64_LOC_SIG) {
        ensure!(eocd_disk_offset >= 20, "ZIP64 定位器偏移无效");
        let loc_offset = eocd_disk_offset - 20;
        let mut loc = [0u8; 20];
        file.seek(SeekFrom::Start(loc_offset))?;
        file.read_exact(&mut loc)?;
        if read_u32_le(&loc, 0)? == ZIP_EOCD64_LOC_SIG {
            let eocd64_offset = read_u64_le(&loc, 8)?;
            ensure!(
                eocd64_offset
                    .checked_add(56)
                    .is_some_and(|end| end <= loc_offset),
                "ZIP64 EOCD 偏移越界"
            );
            let mut rec = [0u8; 56];
            file.seek(SeekFrom::Start(eocd64_offset))?;
            file.read_exact(&mut rec)?;
            ensure!(
                read_u32_le(&rec, 0)? == ZIP_EOCD64_SIG,
                "ZIP64 EOCD 签名无效"
            );
            let total_entries = read_u64_le(&rec, 32)?;
            let cd_size = read_u64_le(&rec, 40)?;
            let cd_offset = read_u64_le(&rec, 48)?;
            ensure!(
                total_entries <= MAX_CHLZ_ENTRIES as u64,
                "ZIP 条目数量超过上限"
            );
            ensure!(cd_size <= MAX_CHLZ_CD_BYTES, "ZIP 中央目录超过 64 MiB 限额");
            ensure!(
                cd_offset
                    .checked_add(cd_size)
                    .is_some_and(|end| end <= eocd64_offset),
                "ZIP64 中央目录越界"
            );
            return Ok((cd_offset, cd_size, total_entries as usize));
        }
        ensure!(!needs_zip64, "缺少 ZIP64 定位器记录");
    }

    ensure!(disk_no == 0 && cd_disk_no == 0, "不支持分卷 ZIP 归档");
    let cd_offset = u64::from(cd_offset_raw);
    let cd_size = u64::from(cd_size_raw);
    ensure!(cd_size <= MAX_CHLZ_CD_BYTES, "ZIP 中央目录超过 64 MiB 限额");
    ensure!(
        cd_offset
            .checked_add(cd_size)
            .is_some_and(|end| end <= eocd_disk_offset),
        "ZIP 中央目录越界"
    );
    Ok((cd_offset, cd_size, usize::from(entries_raw)))
}

fn parse_zip64_extra(
    extra: &[u8],
    uncompressed: &mut u64,
    compressed: &mut u64,
    local_offset: &mut u64,
) -> Result<()> {
    let mut pos = 0usize;
    while pos + 4 <= extra.len() {
        let header_id = read_u16_le(extra, pos)?;
        let data_size = read_u16_le(extra, pos + 2)? as usize;
        let data_start = pos + 4;
        let Some(data_end) = data_start.checked_add(data_size) else {
            break;
        };
        if data_end > extra.len() {
            break;
        }
        if header_id == 0x0001 {
            let mut cur = data_start;
            if *uncompressed == u64::from(u32::MAX) && cur + 8 <= data_end {
                *uncompressed = read_u64_le(extra, cur)?;
                cur += 8;
            }
            if *compressed == u64::from(u32::MAX) && cur + 8 <= data_end {
                *compressed = read_u64_le(extra, cur)?;
                cur += 8;
            }
            if *local_offset == u64::from(u32::MAX) && cur + 8 <= data_end {
                *local_offset = read_u64_le(extra, cur)?;
            }
            break;
        }
        pos = data_end;
    }
    Ok(())
}

impl ChlzZipReader {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let (mut file, file_size) = open_regular_readonly(path)?;
        let (cd_offset, cd_size, expected_entries) = locate_central_directory(&mut file, file_size)?;
        let mut cd_buf = vec![0u8; cd_size as usize];
        file.seek(SeekFrom::Start(cd_offset))?;
        file.read_exact(&mut cd_buf)?;

        let mut entries = HashMap::with_capacity(expected_entries.min(4096));
        let mut order = Vec::with_capacity(expected_entries.min(4096));
        let mut pos = 0usize;
        while pos < cd_buf.len() {
            ensure!(
                order.len() < MAX_CHLZ_ENTRIES,
                "ZIP 条目数超过 {MAX_CHLZ_ENTRIES} 上限"
            );
            ensure!(pos + 46 <= cd_buf.len(), "ZIP 中央目录条目截断");
            ensure!(read_u32_le(&cd_buf, pos)? == ZIP_CD_SIG, "ZIP 中央目录签名无效");

            let version_made_by = read_u16_le(&cd_buf, pos + 4)?;
            let general_flags = read_u16_le(&cd_buf, pos + 8)?;
            ensure!(general_flags & 0x0001 == 0, "不支持加密的 ZIP 归档");
            let compression_method = read_u16_le(&cd_buf, pos + 10)?;
            let crc32 = read_u32_le(&cd_buf, pos + 16)?;
            let mut compressed_size = u64::from(read_u32_le(&cd_buf, pos + 20)?);
            let mut uncompressed_size = u64::from(read_u32_le(&cd_buf, pos + 24)?);
            let name_len = read_u16_le(&cd_buf, pos + 28)? as usize;
            let extra_len = read_u16_le(&cd_buf, pos + 30)? as usize;
            let comment_len = read_u16_le(&cd_buf, pos + 32)? as usize;
            let external_attr = read_u32_le(&cd_buf, pos + 38)?;
            let mut local_header_offset = u64::from(read_u32_le(&cd_buf, pos + 42)?);

            let name_start = pos + 46;
            let name_end = name_start
                .checked_add(name_len)
                .filter(|&end| end <= cd_buf.len())
                .context("ZIP 条目名称越界")?;
            let extra_end = name_end
                .checked_add(extra_len)
                .filter(|&end| end <= cd_buf.len())
                .context("ZIP 扩展字段越界")?;
            let next_pos = extra_end
                .checked_add(comment_len)
                .filter(|&end| end <= cd_buf.len())
                .context("ZIP 注释字段越界")?;

            // Reject Unix symlinks in the archive.
            if (version_made_by >> 8) == 3 {
                let mode = (external_attr >> 16) & 0o170000;
                ensure!(mode != 0o120000, "ZIP 归档不允许包含符号链接条目");
            }

            if compressed_size == u64::from(u32::MAX)
                || uncompressed_size == u64::from(u32::MAX)
                || local_header_offset == u64::from(u32::MAX)
            {
                parse_zip64_extra(
                    &cd_buf[name_end..extra_end],
                    &mut uncompressed_size,
                    &mut compressed_size,
                    &mut local_header_offset,
                )?;
            }

            let raw_name =
                std::str::from_utf8(&cd_buf[name_start..name_end]).context("ZIP 条目名称不是有效 UTF-8")?;
            let name = validate_zip_entry_name(raw_name)?;
            let is_dir = name.ends_with('/');

            if !entries.contains_key(&name) {
                order.push(name.clone());
                entries.insert(
                    name.clone(),
                    ZipEntryInfo {
                        name,
                        compression_method,
                        crc32,
                        compressed_size,
                        uncompressed_size,
                        local_header_offset,
                        is_dir,
                    },
                );
            }
            pos = next_pos;
        }

        Ok(Self {
            file,
            file_size,
            entries,
            order,
        })
    }

    pub(crate) fn file_size(&self) -> u64 {
        self.file_size
    }

    pub(crate) fn entry_names(&self) -> &[String] {
        &self.order
    }

    pub(crate) fn has_chlz_meta_entries(&self) -> bool {
        self.order.iter().any(|name| {
            self.entries
                .get(name)
                .is_some_and(|e| !e.is_dir && parse_meta_entry_index(&e.name).is_some())
        })
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.entries.get(name).is_some_and(|e| !e.is_dir)
    }

    /// Reads an archive entry up to `max_bytes`.
    /// When `allow_truncate` is `false`, exceeding `max_bytes` returns an error.
    /// Returns `(bytes, truncated)`.
    pub(crate) fn read_entry_bounded(
        &mut self,
        name: &str,
        max_bytes: usize,
        allow_truncate: bool,
    ) -> Result<(Vec<u8>, bool)> {
        let entry = self
            .entries
            .get(name)
            .filter(|e| !e.is_dir)
            .with_context(|| format!("ZIP 归档缺少条目：{name}"))?
            .clone();

        ensure!(
            entry
                .local_header_offset
                .checked_add(30)
                .is_some_and(|end| end <= self.file_size),
            "ZIP 本地头偏移越界"
        );
        self.file.seek(SeekFrom::Start(entry.local_header_offset))?;
        let mut lfh = [0u8; 30];
        self.file.read_exact(&mut lfh)?;
        ensure!(read_u32_le(&lfh, 0)? == ZIP_LOCAL_SIG, "ZIP 本地头签名无效");
        let lfh_flags = read_u16_le(&lfh, 6)?;
        ensure!(lfh_flags & 0x0001 == 0, "不支持加密的 ZIP 条目");
        let lfh_name_len = u64::from(read_u16_le(&lfh, 26)?);
        let lfh_extra_len = u64::from(read_u16_le(&lfh, 28)?);

        let data_offset = entry
            .local_header_offset
            .checked_add(30)
            .and_then(|v| v.checked_add(lfh_name_len))
            .and_then(|v| v.checked_add(lfh_extra_len))
            .context("ZIP 条目数据偏移溢出")?;
        ensure!(
            data_offset
                .checked_add(entry.compressed_size)
                .is_some_and(|end| end <= self.file_size),
            "ZIP 条目压缩数据越界"
        );
        self.file.seek(SeekFrom::Start(data_offset))?;

        let read_limit = (max_bytes as u64).saturating_add(1);
        let mut out = Vec::with_capacity(
            entry
                .uncompressed_size
                .min(max_bytes as u64)
                .min(256 * 1024) as usize,
        );

        match entry.compression_method {
            0 => {
                let take_len = entry.compressed_size.min(read_limit);
                (&mut self.file).take(take_len).read_to_end(&mut out)?;
            }
            8 => {
                let compressed = (&mut self.file).take(entry.compressed_size);
                let mut decoder = DeflateDecoder::new(compressed).take(read_limit);
                decoder
                    .read_to_end(&mut out)
                    .with_context(|| format!("ZIP 条目 Deflate 解压失败：{name}"))?;
            }
            method => bail!("不支持的 ZIP 压缩算法 ({method})：{name}"),
        }

        let truncated = if out.len() > max_bytes {
            if !allow_truncate {
                bail!("ZIP 条目 {name} 解压体积超过 {max_bytes} 字节限额");
            }
            out.truncate(max_bytes);
            true
        } else {
            false
        };

        if !truncated {
            let actual_crc = crc32fast::hash(&out);
            ensure!(
                actual_crc == entry.crc32,
                "ZIP 条目 {name} CRC-32 校验失败（期望 {:08x}，实际 {:08x}）",
                entry.crc32,
                actual_crc
            );
        }

        Ok((out, truncated))
    }
}

/// Returns `true` when `path` is a regular non-symlink ZIP archive containing `.chlz` metadata entries.
pub(crate) fn is_chlz_zip_file(path: &Path) -> bool {
    ChlzZipReader::open(path).is_ok_and(|reader| reader.has_chlz_meta_entries())
}
