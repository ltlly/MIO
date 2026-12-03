//! External project and session archive detection and direct streaming import.

pub(crate) mod chlz;
mod chlz_zip;
pub(crate) mod direct_import;
pub(crate) mod import;

pub(crate) use direct_import::MAX_REPEATER_TITLE_UNITS;

pub(crate) const HEADER_SIZE: u64 = 72;
pub(crate) const MAGIC: [u8; 4] = [0x66, 0x85, 0x82, 0x80];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExternalArchiveKind {
    BinaryProject,
    ChlzSession,
}

/// Detects whether `path` is a supported external archive (binary project archive or `.chlz` ZIP session archive).
pub(crate) fn detect_external_archive_kind(path: &std::path::Path) -> Option<ExternalArchiveKind> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let mut header = [0u8; 4];
    std::io::Read::read_exact(&mut file, &mut header).ok()?;
    if header == MAGIC {
        return Some(ExternalArchiveKind::BinaryProject);
    }
    if header == chlz_zip::ZIP_LOCAL_MAGIC && chlz_zip::is_chlz_zip_file(path) {
        return Some(ExternalArchiveKind::ChlzSession);
    }
    None
}

/// Returns `true` when `path` is a regular file matching a supported external archive format.
pub fn is_external_archive_file(path: &std::path::Path) -> bool {
    detect_external_archive_kind(path).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn is_external_archive_file_checks_magic_and_regular_file_type() {
        let dir = tempfile::tempdir().unwrap();

        let valid = dir.path().join("valid.archive");
        let mut bytes = vec![0u8; HEADER_SIZE as usize];
        bytes[..4].copy_from_slice(&MAGIC);
        fs::write(&valid, &bytes).unwrap();
        assert!(is_external_archive_file(&valid));

        let short_magic = dir.path().join("magic-only.archive");
        fs::write(&short_magic, MAGIC).unwrap();
        assert!(is_external_archive_file(&short_magic));

        let truncated = dir.path().join("truncated.archive");
        fs::write(&truncated, &MAGIC[..3]).unwrap();
        assert!(!is_external_archive_file(&truncated));

        let wrong_magic = dir.path().join("wrong.archive");
        fs::write(&wrong_magic, b"SQLite format 3\0").unwrap();
        assert!(!is_external_archive_file(&wrong_magic));

        assert!(!is_external_archive_file(dir.path()));
        assert!(!is_external_archive_file(&dir.path().join("missing.archive")));

        #[cfg(unix)]
        {
            let link = dir.path().join("link.archive");
            std::os::unix::fs::symlink(&valid, &link).unwrap();
            assert!(!is_external_archive_file(&link));
        }
    }
}
