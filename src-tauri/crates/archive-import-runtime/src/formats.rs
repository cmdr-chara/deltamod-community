use super::*;

struct LimitedWriter<'a, C> {
    file: File,
    written: u64,
    limit: u64,
    cancelled: &'a C,
}

impl<C: Fn() -> bool> Write for LimitedWriter<'_, C> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if (self.cancelled)() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let next = self
            .written
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| io::Error::other("LZMA output size overflow"))?;
        if next > self.limit {
            return Err(io::Error::other("LZMA output size limit exceeded"));
        }
        let written = self.file.write(bytes)?;
        self.written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn decode_lzma<C: Fn() -> bool>(
    archive: &ArchiveSource,
    limit: u64,
    cancelled: &C,
) -> Result<tempfile::NamedTempFile, ImportError> {
    let decoded = tempfile::NamedTempFile::new()?;
    let mut writer = LimitedWriter {
        file: clone_file_at_start(decoded.as_file())?,
        written: 0,
        limit,
        cancelled,
    };
    lzma_rs::lzma_decompress(
        &mut BufReader::new(clone_file_at_start(&archive.file)?),
        &mut writer,
    )
    .map_err(|error| {
        if cancelled() {
            ImportError::Cancelled
        } else {
            ImportError::Format(error.to_string())
        }
    })?;
    writer.flush()?;
    Ok(decoded)
}

pub(crate) fn decode_lzma_once<C: Fn() -> bool>(
    archive: &ArchiveSource,
    format: ArchiveFormat,
    limits: Limits,
    cancelled: &C,
) -> Result<Option<tempfile::NamedTempFile>, ImportError> {
    if format != ArchiveFormat::TarLzma {
        return Ok(None);
    }
    decode_lzma(archive, limits.max_expanded_bytes, cancelled).map(Some)
}

pub fn detect_format(path: &Path) -> Result<ArchiveFormat, ImportError> {
    let source = open_archive_source(path)?;
    detect_format_file(&source)
}

pub(crate) fn detect_format_file(source: &ArchiveSource) -> Result<ArchiveFormat, ImportError> {
    let mut file = clone_file_at_start(&source.file)?;
    let mut signature = [0_u8; 8];
    let read = file.read(&mut signature)?;
    let bytes = &signature[..read];
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        return Ok(ArchiveFormat::Zip);
    }
    if bytes.starts_with(b"7z\xBC\xAF\x27\x1C") {
        return Ok(ArchiveFormat::SevenZip);
    }
    if bytes.starts_with(&[0x1f, 0x8b]) {
        return Ok(ArchiveFormat::TarGz);
    }
    // RAR starts with "Rar!" (0x52), which would otherwise pass the LZMA property check.
    if bytes.starts_with(b"Rar!\x1a\x07") {
        return Err(ImportError::Rar);
    }
    // LZMA-alone property bytes are 0..=224. The following dictionary size is
    // validated by the decoder; tar validation prevents treating arbitrary data as an archive.
    if bytes.first().is_some_and(|value| *value <= 224) {
        return Ok(ArchiveFormat::TarLzma);
    }
    Err(ImportError::Unsupported)
}
