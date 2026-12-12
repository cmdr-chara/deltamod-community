use super::*;

#[derive(Clone, Copy)]
pub(super) enum ExpectedMedia {
    Exact(MediaType),
}

impl ExpectedMedia {
    pub(super) const fn media_type(self) -> MediaType {
        match self {
            Self::Exact(expected) => expected,
        }
    }
}

pub(super) fn is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

pub(super) struct HashedSource {
    pub(super) sha256: Sha256Digest,
    pub(super) length: u64,
    pub(super) file: fs::File,
}

pub(super) fn open_ancestor_handles(root: &Path, relative: &str) -> Result<Vec<Arc<fs::File>>> {
    let components = relative.split('/').collect::<Vec<_>>();
    if components.is_empty() {
        return Err(RecipeError::UnsafeSource);
    }

    let mut current = root.to_path_buf();
    let mut handles = Vec::with_capacity(components.len().saturating_sub(1));
    for component in &components[..components.len() - 1] {
        current.push(component);
        let handle = open_no_follow(&current, true).map_err(RecipeError::SourceIo)?;
        let metadata = handle.metadata().map_err(RecipeError::SourceIo)?;
        if !metadata.is_dir() || is_link_or_reparse(&metadata) {
            return Err(RecipeError::UnsafeSource);
        }
        handles.push(Arc::new(handle));
    }
    Ok(handles)
}

pub(super) fn hash_no_follow(path: &Path, expected_media: MediaType) -> Result<HashedSource> {
    let file = open_no_follow(path, false).map_err(RecipeError::SourceIo)?;
    let before = file.metadata().map_err(RecipeError::SourceIo)?;
    if !before.is_file() || is_link_or_reparse(&before) {
        return Err(RecipeError::UnsafeSource);
    }
    if before.len() > MAX_SOURCE_BYTES {
        return Err(RecipeError::SourceTooLarge);
    }

    let (mut file, sha256) = validate_opened_media(file, before.len(), expected_media)?;
    let after = file.metadata().map_err(RecipeError::SourceIo)?;
    if after.len() != before.len() || !after.is_file() || is_link_or_reparse(&after) {
        return Err(RecipeError::UnsafeSource);
    }
    file.rewind().map_err(RecipeError::SourceIo)?;
    Ok(HashedSource {
        sha256,
        length: before.len(),
        file,
    })
}

pub(crate) fn validate_opened_media<R: Read>(
    reader: R,
    length: u64,
    expected_media: MediaType,
) -> Result<(R, Sha256Digest)> {
    let mut reader = HashingReader::new(reader);
    validate_media(&mut reader, length, expected_media)?;
    if reader.bytes_read() != length {
        return Err(RecipeError::SourceMediaMismatch);
    }
    let mut extra = [0_u8; 1];
    if reader.read(&mut extra).map_err(RecipeError::SourceIo)? != 0 {
        return Err(RecipeError::UnsafeSource);
    }
    let (reader, hash) = reader.finish();
    Ok((reader, Sha256Digest::from_hash(hash)))
}

pub(super) struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
    bytes_read: u64,
}

impl<R> HashingReader<R> {
    pub(super) fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes_read: 0,
        }
    }

    pub(super) const fn bytes_read(&self) -> u64 {
        self.bytes_read
    }

    pub(super) fn finish(self) -> (R, [u8; 32]) {
        (self.inner, self.hasher.finalize().into())
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.bytes_read >= MAX_SOURCE_BYTES {
            return Ok(0);
        }
        let remaining = usize::try_from(MAX_SOURCE_BYTES - self.bytes_read).unwrap_or(usize::MAX);
        let permitted = buffer.len().min(remaining);
        let read = self.inner.read(&mut buffer[..permitted])?;
        self.bytes_read = self
            .bytes_read
            .checked_add(read as u64)
            .ok_or_else(|| io::Error::other("source byte count overflow"))?;
        self.hasher.update(&buffer[..read]);
        Ok(read)
    }
}

pub(super) fn validate_media<R: Read>(
    reader: &mut HashingReader<R>,
    total_length: u64,
    expected_media: MediaType,
) -> Result<()> {
    if total_length > MAX_SOURCE_BYTES {
        return Err(RecipeError::SourceTooLarge);
    }
    match expected_media {
        MediaType::Png => validate_png(reader, total_length),
        MediaType::Ogg => validate_ogg(reader, total_length),
        MediaType::Wav => validate_wave(reader, total_length),
    }
}

fn validate_png<R: Read>(reader: &mut HashingReader<R>, total_length: u64) -> Result<()> {
    const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    const MAX_DIMENSION: u32 = 16_384;
    const MAX_PIXELS: u64 = 100_000_000;

    let mut signature = [0_u8; 8];
    read_media_exact(reader, &mut signature)?;
    if &signature != PNG_SIGNATURE {
        return Err(RecipeError::SourceMediaMismatch);
    }

    let mut saw_ihdr = false;
    let mut saw_plte = false;
    let mut saw_idat = false;
    let mut idat_ended = false;
    let mut color_type = 0_u8;
    loop {
        ensure_remaining(total_length, reader.bytes_read(), 12)?;
        let mut length_bytes = [0_u8; 4];
        let mut chunk_type = [0_u8; 4];
        read_media_exact(reader, &mut length_bytes)?;
        read_media_exact(reader, &mut chunk_type)?;
        let chunk_length = u64::from(u32::from_be_bytes(length_bytes));
        ensure_remaining(
            total_length,
            reader.bytes_read(),
            chunk_length
                .checked_add(4)
                .ok_or(RecipeError::SourceMediaMismatch)?,
        )?;
        if !chunk_type.iter().all(u8::is_ascii_alphabetic) || !chunk_type[2].is_ascii_uppercase() {
            return Err(RecipeError::SourceMediaMismatch);
        }
        if !saw_ihdr && &chunk_type != b"IHDR" {
            return Err(RecipeError::SourceMediaMismatch);
        }
        if chunk_type[0].is_ascii_uppercase()
            && !matches!(&chunk_type, b"IHDR" | b"PLTE" | b"IDAT" | b"IEND")
        {
            return Err(RecipeError::SourceMediaMismatch);
        }
        if saw_idat && &chunk_type != b"IDAT" {
            idat_ended = true;
        }
        if idat_ended && &chunk_type == b"IDAT" {
            return Err(RecipeError::SourceMediaMismatch);
        }

        let mut crc = PngCrc::new();
        crc.update(&chunk_type);
        match &chunk_type {
            b"IHDR" => {
                if saw_ihdr || chunk_length != 13 {
                    return Err(RecipeError::SourceMediaMismatch);
                }
                let mut ihdr = [0_u8; 13];
                read_media_exact(reader, &mut ihdr)?;
                crc.update(&ihdr);
                let width = u32::from_be_bytes(ihdr[0..4].try_into().expect("IHDR width"));
                let height = u32::from_be_bytes(ihdr[4..8].try_into().expect("IHDR height"));
                color_type = ihdr[9];
                if width == 0
                    || height == 0
                    || width > MAX_DIMENSION
                    || height > MAX_DIMENSION
                    || u64::from(width) * u64::from(height) > MAX_PIXELS
                    || !valid_png_depth(ihdr[8], color_type)
                    || ihdr[10] != 0
                    || ihdr[11] != 0
                    || !matches!(ihdr[12], 0 | 1)
                {
                    return Err(RecipeError::SourceMediaMismatch);
                }
                saw_ihdr = true;
            }
            b"PLTE" => {
                if !saw_ihdr
                    || saw_plte
                    || saw_idat
                    || chunk_length == 0
                    || chunk_length > 768
                    || chunk_length % 3 != 0
                    || matches!(color_type, 0 | 4)
                {
                    return Err(RecipeError::SourceMediaMismatch);
                }
                consume_media(reader, chunk_length, |bytes| crc.update(bytes))?;
                saw_plte = true;
            }
            b"IDAT" => {
                if !saw_ihdr || chunk_length == 0 || (color_type == 3 && !saw_plte) {
                    return Err(RecipeError::SourceMediaMismatch);
                }
                consume_media(reader, chunk_length, |bytes| crc.update(bytes))?;
                saw_idat = true;
            }
            b"IEND" => {
                if chunk_length != 0 || !saw_idat {
                    return Err(RecipeError::SourceMediaMismatch);
                }
            }
            _ => consume_media(reader, chunk_length, |bytes| crc.update(bytes))?,
        }

        let mut expected_crc = [0_u8; 4];
        read_media_exact(reader, &mut expected_crc)?;
        if crc.finish() != u32::from_be_bytes(expected_crc) {
            return Err(RecipeError::SourceMediaMismatch);
        }
        if &chunk_type == b"IEND" {
            return if reader.bytes_read() == total_length {
                Ok(())
            } else {
                Err(RecipeError::SourceMediaMismatch)
            };
        }
    }
}

fn valid_png_depth(bit_depth: u8, color_type: u8) -> bool {
    matches!(
        (color_type, bit_depth),
        (0, 1 | 2 | 4 | 8 | 16) | (2, 8 | 16) | (3, 1 | 2 | 4 | 8) | (4, 8 | 16) | (6, 8 | 16)
    )
}

pub(super) struct PngCrc(u32);

impl PngCrc {
    pub(super) const fn new() -> Self {
        Self(u32::MAX)
    }

    pub(super) fn update(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u32::from(*byte);
            for _ in 0..8 {
                self.0 = if self.0 & 1 == 0 {
                    self.0 >> 1
                } else {
                    (self.0 >> 1) ^ 0xedb8_8320
                };
            }
        }
    }

    pub(super) const fn finish(self) -> u32 {
        !self.0
    }
}

fn validate_ogg<R: Read>(reader: &mut HashingReader<R>, total_length: u64) -> Result<()> {
    let mut page_index = 0_u64;
    let mut expected_serial = None;
    let mut expected_sequence = 0_u32;
    let mut expects_continuation = false;
    let mut saw_payload = false;

    while reader.bytes_read() < total_length {
        ensure_remaining(total_length, reader.bytes_read(), 27)?;
        let mut header = [0_u8; 27];
        read_media_exact(reader, &mut header)?;
        if &header[..4] != b"OggS" || header[4] != 0 || header[5] & !0x07 != 0 {
            return Err(RecipeError::SourceMediaMismatch);
        }

        let flags = header[5];
        let continued = flags & 0x01 != 0;
        let beginning = flags & 0x02 != 0;
        let ending = flags & 0x04 != 0;
        if (page_index == 0 && (!beginning || continued))
            || (page_index != 0 && (beginning || continued != expects_continuation))
        {
            return Err(RecipeError::SourceMediaMismatch);
        }

        let serial = u32::from_le_bytes(header[14..18].try_into().expect("Ogg serial"));
        let sequence = u32::from_le_bytes(header[18..22].try_into().expect("Ogg sequence"));
        if expected_serial.is_some_and(|expected| expected != serial)
            || sequence != expected_sequence
        {
            return Err(RecipeError::SourceMediaMismatch);
        }
        expected_serial.get_or_insert(serial);
        expected_sequence = expected_sequence.wrapping_add(1);

        let expected_checksum =
            u32::from_le_bytes(header[22..26].try_into().expect("Ogg checksum"));
        header[22..26].fill(0);
        let mut checksum = OggChecksum::new();
        checksum.update(&header);

        let segment_count = usize::from(header[26]);
        ensure_remaining(
            total_length,
            reader.bytes_read(),
            u64::try_from(segment_count).expect("Ogg segment count fits u64"),
        )?;
        let mut lacing = [0_u8; 255];
        read_media_exact(reader, &mut lacing[..segment_count])?;
        checksum.update(&lacing[..segment_count]);
        let payload_length = lacing[..segment_count]
            .iter()
            .map(|value| u64::from(*value))
            .sum::<u64>();
        ensure_remaining(total_length, reader.bytes_read(), payload_length)?;
        consume_media(reader, payload_length, |bytes| checksum.update(bytes))?;
        if checksum.finish() != expected_checksum {
            return Err(RecipeError::SourceMediaMismatch);
        }

        saw_payload |= payload_length != 0;
        expects_continuation = lacing[..segment_count]
            .last()
            .is_some_and(|value| *value == u8::MAX);
        page_index += 1;

        if ending {
            if !saw_payload || expects_continuation || reader.bytes_read() != total_length {
                return Err(RecipeError::SourceMediaMismatch);
            }
            return Ok(());
        }
    }

    Err(RecipeError::SourceMediaMismatch)
}

pub(super) struct OggChecksum(u32);

impl OggChecksum {
    pub(super) const fn new() -> Self {
        Self(0)
    }

    pub(super) fn update(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u32::from(*byte) << 24;
            for _ in 0..8 {
                self.0 = if self.0 & 0x8000_0000 == 0 {
                    self.0 << 1
                } else {
                    (self.0 << 1) ^ 0x04c1_1db7
                };
            }
        }
    }

    pub(super) const fn finish(self) -> u32 {
        self.0
    }
}

fn validate_wave<R: Read>(reader: &mut HashingReader<R>, total_length: u64) -> Result<()> {
    let mut header = [0_u8; 12];
    read_media_exact(reader, &mut header)?;
    if &header[..4] != b"RIFF" || &header[8..12] != b"WAVE" {
        return Err(RecipeError::SourceMediaMismatch);
    }
    let declared_length = u64::from(u32::from_le_bytes(
        header[4..8].try_into().expect("RIFF size"),
    ))
    .checked_add(8)
    .ok_or(RecipeError::SourceMediaMismatch)?;
    if declared_length != total_length {
        return Err(RecipeError::SourceMediaMismatch);
    }

    let mut saw_fmt = false;
    let mut saw_data = false;
    let mut block_align = None;
    while reader.bytes_read() < total_length {
        ensure_remaining(total_length, reader.bytes_read(), 8)?;
        let mut chunk_header = [0_u8; 8];
        read_media_exact(reader, &mut chunk_header)?;
        let chunk_length = u64::from(u32::from_le_bytes(
            chunk_header[4..8].try_into().expect("WAVE chunk size"),
        ));
        let padded_length = chunk_length
            .checked_add(chunk_length & 1)
            .ok_or(RecipeError::SourceMediaMismatch)?;
        ensure_remaining(total_length, reader.bytes_read(), padded_length)?;

        match &chunk_header[..4] {
            b"fmt " => {
                if saw_fmt || saw_data || chunk_length < 16 {
                    return Err(RecipeError::SourceMediaMismatch);
                }
                let mut format = [0_u8; 16];
                read_media_exact(reader, &mut format)?;
                block_align = Some(validate_wave_format(&format, chunk_length)?);
                consume_media(reader, chunk_length - 16, |_| {})?;
                saw_fmt = true;
            }
            b"data" => {
                let Some(frame_length) = block_align else {
                    return Err(RecipeError::SourceMediaMismatch);
                };
                if !saw_fmt
                    || saw_data
                    || chunk_length == 0
                    || chunk_length % u64::from(frame_length) != 0
                {
                    return Err(RecipeError::SourceMediaMismatch);
                }
                consume_media(reader, chunk_length, |_| {})?;
                saw_data = true;
            }
            _ => consume_media(reader, chunk_length, |_| {})?,
        }
        if chunk_length & 1 != 0 {
            let mut padding = [0_u8; 1];
            read_media_exact(reader, &mut padding)?;
        }
    }

    if saw_fmt && saw_data {
        Ok(())
    } else {
        Err(RecipeError::SourceMediaMismatch)
    }
}

fn validate_wave_format(format: &[u8; 16], chunk_length: u64) -> Result<u16> {
    let encoding = u16::from_le_bytes(format[0..2].try_into().expect("WAVE encoding"));
    let channels = u16::from_le_bytes(format[2..4].try_into().expect("WAVE channels"));
    let sample_rate = u32::from_le_bytes(format[4..8].try_into().expect("WAVE sample rate"));
    let byte_rate = u32::from_le_bytes(format[8..12].try_into().expect("WAVE byte rate"));
    let block_align = u16::from_le_bytes(format[12..14].try_into().expect("WAVE block align"));
    let bits_per_sample =
        u16::from_le_bytes(format[14..16].try_into().expect("WAVE bits per sample"));

    if !matches!(encoding, 1 | 3 | 0xfffe)
        || (encoding == 0xfffe && chunk_length < 40)
        || !(1..=32).contains(&channels)
        || !(1..=384_000).contains(&sample_rate)
        || bits_per_sample == 0
        || bits_per_sample > 64
        || bits_per_sample % 8 != 0
        || (encoding == 3 && !matches!(bits_per_sample, 32 | 64))
    {
        return Err(RecipeError::SourceMediaMismatch);
    }

    let expected_block_align = u32::from(channels) * u32::from(bits_per_sample / 8);
    let expected_byte_rate = sample_rate
        .checked_mul(expected_block_align)
        .ok_or(RecipeError::SourceMediaMismatch)?;
    if u32::from(block_align) != expected_block_align || byte_rate != expected_byte_rate {
        return Err(RecipeError::SourceMediaMismatch);
    }
    Ok(block_align)
}

fn ensure_remaining(total_length: u64, consumed: u64, required: u64) -> Result<()> {
    if required > total_length.saturating_sub(consumed) {
        return Err(RecipeError::SourceMediaMismatch);
    }
    Ok(())
}

fn read_media_exact(reader: &mut impl Read, buffer: &mut [u8]) -> Result<()> {
    match reader.read_exact(buffer) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            Err(RecipeError::SourceMediaMismatch)
        }
        Err(error) => Err(RecipeError::SourceIo(error)),
    }
}

fn consume_media(
    reader: &mut impl Read,
    mut remaining: u64,
    mut inspect: impl FnMut(&[u8]),
) -> Result<()> {
    let mut buffer = [0_u8; 16 * 1024];
    while remaining != 0 {
        let length = usize::try_from(remaining.min(buffer.len() as u64))
            .expect("bounded media read length fits usize");
        read_media_exact(reader, &mut buffer[..length])?;
        inspect(&buffer[..length]);
        remaining -= length as u64;
    }
    Ok(())
}

pub(super) fn open_no_follow(path: &Path, directory: bool) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        let flags = FILE_FLAG_OPEN_REPARSE_POINT
            | if directory {
                FILE_FLAG_BACKUP_SEMANTICS
            } else {
                0
            };
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
        options.custom_flags(flags).share_mode(share);
    }

    #[cfg(not(windows))]
    let _ = directory;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0o400_000;
        options.custom_flags(O_NOFOLLOW);
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0x100;
        options.custom_flags(O_NOFOLLOW);
    }

    #[cfg(not(any(
        windows,
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    return Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no-follow open is unsupported on this platform",
    ));

    options.open(path)
}
