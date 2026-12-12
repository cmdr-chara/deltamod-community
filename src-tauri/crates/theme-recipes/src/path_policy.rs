use crate::{
    AudioFormat, MediaType, RecipeError, Result, RightsAttestation, SourceSlot, ValidatedRecipe,
};
use deltamod_product_contracts::{PreflightTransactionRoot, ValidatedRelativePath};
use serde::{de, ser::SerializeStruct, Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    io::{self, Read, Seek},
    path::{Path, PathBuf},
    sync::Arc,
};

mod media;

pub(crate) use media::validate_opened_media;
use media::{
    hash_no_follow, is_link_or_reparse, open_ancestor_handles, open_no_follow, ExpectedMedia,
};

pub const MAX_SOURCE_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SourceIdentifier(String);

impl SourceIdentifier {
    pub fn parse(value: &str) -> Result<Self> {
        if value.is_empty()
            || value.len() > 128
            || !value
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_alphanumeric())
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            || matches!(value, "." | "..")
        {
            return Err(RecipeError::InvalidSourceIdentifier);
        }
        Ok(Self(value.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SourceIdentifier {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("SourceIdentifier")
            .field(&self.0)
            .finish()
    }
}

impl Serialize for SourceIdentifier {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for SourceIdentifier {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(de::Error::custom)
    }
}

#[derive(Clone, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Sha256Digest(String);

impl Sha256Digest {
    pub fn parse(value: &str) -> Result<Self> {
        if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(RecipeError::InvalidSha256);
        }
        Ok(Self(value.to_ascii_lowercase()))
    }

    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self::from_hash(Sha256::digest(bytes).into())
    }

    fn from_hash(hash: [u8; 32]) -> Self {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut value = String::with_capacity(64);
        for byte in hash {
            value.push(char::from(HEX[usize::from(byte >> 4)]));
            value.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        Self(value)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Sha256Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("Sha256Digest")
            .field(&self.0)
            .finish()
    }
}

impl Serialize for Sha256Digest {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Sha256Digest {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(de::Error::custom)
    }
}

/// Host-local selector input.
///
/// Deserialization accepts the validated source-relative path needed by the trusted selector,
/// while diagnostic serialization deliberately emits a redaction marker. It is not a round-trip
/// wire contract and must not be used to move source paths across IPC.
#[derive(Clone, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SelectorCandidate {
    pub slot: SourceSlot,
    pub identifier: SourceIdentifier,
    pub relative_path: ValidatedRelativePath,
}

impl fmt::Debug for SelectorCandidate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SelectorCandidate")
            .field("slot", &self.slot)
            .field("identifier", &self.identifier)
            .field("relative_path", &"<redacted>")
            .finish()
    }
}

impl Serialize for SelectorCandidate {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("SelectorCandidate", 3)?;
        state.serialize_field("slot", &self.slot)?;
        state.serialize_field("identifier", &self.identifier)?;
        state.serialize_field("relativePath", "<redacted>")?;
        state.end()
    }
}

impl SelectorCandidate {
    pub fn new(slot: SourceSlot, identifier: &str, relative_path: &str) -> Result<Self> {
        Ok(Self {
            slot,
            identifier: SourceIdentifier::parse(identifier)?,
            relative_path: ValidatedRelativePath::parse(relative_path)?,
        })
    }
}

#[derive(Clone)]
pub struct ValidatedSelector {
    slot: SourceSlot,
    identifier: SourceIdentifier,
    relative_path: ValidatedRelativePath,
    sha256: Sha256Digest,
    length: u64,
    ancestor_handles: Vec<Arc<fs::File>>,
    source_handle: Arc<fs::File>,
    media_type: MediaType,
}

impl PartialEq for ValidatedSelector {
    fn eq(&self, other: &Self) -> bool {
        self.slot == other.slot
            && self.identifier == other.identifier
            && self.relative_path == other.relative_path
            && self.sha256 == other.sha256
            && self.length == other.length
            && self.media_type == other.media_type
            && self.ancestor_handles.len() == other.ancestor_handles.len()
            && self
                .ancestor_handles
                .iter()
                .zip(&other.ancestor_handles)
                .all(|(left, right)| Arc::ptr_eq(left, right))
            && Arc::ptr_eq(&self.source_handle, &other.source_handle)
    }
}

impl Eq for ValidatedSelector {}

impl fmt::Debug for ValidatedSelector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ValidatedSelector")
            .field("slot", &self.slot)
            .field("identifier", &self.identifier)
            .field("relative_path", &"<redacted>")
            .field("sha256", &self.sha256)
            .field("length", &self.length)
            .field("filesystem_identity", &"<retained-handle>")
            .field("media_type", &self.media_type)
            .finish()
    }
}

impl ValidatedSelector {
    #[must_use]
    pub const fn slot(&self) -> SourceSlot {
        self.slot
    }

    #[must_use]
    pub const fn identifier(&self) -> &SourceIdentifier {
        &self.identifier
    }

    #[must_use]
    pub const fn relative_path(&self) -> &ValidatedRelativePath {
        &self.relative_path
    }

    #[must_use]
    pub const fn sha256(&self) -> &Sha256Digest {
        &self.sha256
    }

    #[must_use]
    pub const fn length(&self) -> u64 {
        self.length
    }

    #[must_use]
    pub(crate) fn ancestor_handles(&self) -> &[Arc<fs::File>] {
        &self.ancestor_handles
    }

    pub(crate) fn source_handle(&self) -> &Arc<fs::File> {
        &self.source_handle
    }

    #[must_use]
    pub const fn media_type(&self) -> MediaType {
        self.media_type
    }
}

#[derive(Clone)]
pub struct SelectedGameRoot {
    boundary: PreflightTransactionRoot,
    handle: Arc<fs::File>,
}

impl fmt::Debug for SelectedGameRoot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SelectedGameRoot")
            .field("canonical_path", &"<redacted>")
            .finish()
    }
}

impl SelectedGameRoot {
    pub fn open_user_selected(path: &Path) -> Result<Self> {
        if !path.is_absolute() {
            return Err(RecipeError::GameRootMustBeAbsolute);
        }
        let boundary = PreflightTransactionRoot::open(path)?;
        let handle =
            open_no_follow(boundary.canonical_path(), true).map_err(RecipeError::SourceIo)?;
        let metadata = handle.metadata().map_err(RecipeError::SourceIo)?;
        if !metadata.is_dir() || is_link_or_reparse(&metadata) {
            return Err(RecipeError::UnsafeSource);
        }
        Ok(Self {
            boundary,
            handle: Arc::new(handle),
        })
    }

    #[must_use]
    pub fn canonical_path(&self) -> &Path {
        self.boundary.canonical_path()
    }

    pub(crate) fn handle(&self) -> &Arc<fs::File> {
        &self.handle
    }

    fn check_open_roots(&self) -> Result<()> {
        let metadata = self.handle.metadata().map_err(RecipeError::SourceIo)?;
        let current = open_no_follow(self.canonical_path(), true).map_err(RecipeError::SourceIo)?;
        let current_metadata = current.metadata().map_err(RecipeError::SourceIo)?;
        if !metadata.is_dir()
            || is_link_or_reparse(&metadata)
            || !current_metadata.is_dir()
            || is_link_or_reparse(&current_metadata)
        {
            return Err(RecipeError::UnsafeSource);
        }
        Ok(())
    }

    pub fn validate_selectors(
        &self,
        recipe: &ValidatedRecipe,
        candidates: &[SelectorCandidate],
        attestation: RightsAttestation,
    ) -> Result<ValidatedSelectors> {
        if !attestation.is_accepted() {
            return Err(RecipeError::RightsAttestationRequired);
        }
        self.check_open_roots()?;
        let mut by_slot = BTreeMap::new();
        let mut identifiers = BTreeSet::new();
        let mut paths = BTreeSet::new();
        for candidate in candidates {
            if by_slot.insert(candidate.slot, candidate).is_some()
                || !identifiers.insert(candidate.identifier.clone())
                || !paths.insert(candidate.relative_path.clone())
            {
                return Err(RecipeError::DuplicateSelector);
            }
        }
        for slot in SourceSlot::ALL {
            if !by_slot.contains_key(&slot) {
                return Err(RecipeError::MissingSelector(slot));
            }
        }

        let background = self.inspect_selector(
            by_slot[&SourceSlot::Background],
            ExpectedMedia::Exact(MediaType::Png),
        )?;
        let music_type = match recipe.definition().output.audio_format {
            AudioFormat::Ogg => MediaType::Ogg,
            AudioFormat::Wav => MediaType::Wav,
        };
        let music = self.inspect_selector(
            by_slot[&SourceSlot::Music],
            ExpectedMedia::Exact(music_type),
        )?;

        self.check_open_roots()?;
        Ok(ValidatedSelectors {
            root: self.canonical_path().to_path_buf(),
            root_handle: Arc::clone(&self.handle),
            recipe_id: recipe.id(),
            background,
            music,
        })
    }

    fn inspect_selector(
        &self,
        candidate: &SelectorCandidate,
        expected: ExpectedMedia,
    ) -> Result<ValidatedSelector> {
        let path = self.boundary.inspect(&candidate.relative_path)?;
        let path_metadata = fs::symlink_metadata(&path).map_err(RecipeError::SourceIo)?;
        if !path_metadata.is_file() || is_link_or_reparse(&path_metadata) {
            return Err(RecipeError::UnsafeSource);
        }
        let resolved = fs::canonicalize(&path).map_err(RecipeError::SourceIo)?;
        if !resolved.starts_with(self.canonical_path()) {
            return Err(RecipeError::UnsafeSource);
        }

        let ancestor_handles =
            open_ancestor_handles(self.canonical_path(), candidate.relative_path.as_str())?;
        let media_type = expected.media_type();
        let evidence = hash_no_follow(&path, media_type)?;
        self.check_open_roots()?;

        Ok(ValidatedSelector {
            slot: candidate.slot,
            identifier: candidate.identifier.clone(),
            relative_path: candidate.relative_path.clone(),
            sha256: evidence.sha256,
            length: evidence.length,
            ancestor_handles,
            source_handle: Arc::new(evidence.file),
            media_type,
        })
    }
}

/// Validated source capabilities remain host-only and intentionally cannot be serialized.
///
/// ```compile_fail
/// fn requires_serialize<T: serde::Serialize>() {}
/// requires_serialize::<deltamod_theme_recipes::ValidatedSelectors>();
/// ```
#[derive(Clone)]
pub struct ValidatedSelectors {
    root: PathBuf,
    root_handle: Arc<fs::File>,
    recipe_id: crate::RecipeId,
    background: ValidatedSelector,
    music: ValidatedSelector,
}

impl fmt::Debug for ValidatedSelectors {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ValidatedSelectors")
            .field("root", &"<redacted>")
            .field("root_identity", &"<retained-handle>")
            .field("recipe_id", &self.recipe_id)
            .field("background", &"<redacted>")
            .field("music", &"<redacted>")
            .finish()
    }
}

impl ValidatedSelectors {
    #[must_use]
    pub const fn background(&self) -> &ValidatedSelector {
        &self.background
    }

    #[must_use]
    pub const fn music(&self) -> &ValidatedSelector {
        &self.music
    }

    pub(crate) fn matches(&self, root: &SelectedGameRoot, recipe: &ValidatedRecipe) -> bool {
        self.root == root.canonical_path()
            && Arc::ptr_eq(&self.root_handle, root.handle())
            && self.recipe_id == recipe.id()
    }
}

#[cfg(test)]
mod tests {
    use super::media::{validate_media, HashingReader, OggChecksum, PngCrc};
    use super::*;
    use std::io::Cursor;

    #[test]
    fn digest_parser_normalizes_case() {
        let uppercase = "AA".repeat(32);
        assert_eq!(
            Sha256Digest::parse(&uppercase).unwrap().as_str(),
            "aa".repeat(32)
        );
        assert!(Sha256Digest::parse("not-a-hash").is_err());
    }

    #[test]
    fn structurally_valid_synthetic_media_is_accepted() {
        assert!(validate_bytes(&synthetic_png(), MediaType::Png).is_ok());
        assert!(validate_bytes(&synthetic_ogg(0x06), MediaType::Ogg).is_ok());
        assert!(validate_bytes(&synthetic_wave(1, 8, Some(1)), MediaType::Wav).is_ok());
    }

    #[test]
    fn wave_complete_one_and_multi_frame_controls_are_accepted() {
        for data_length in [4, 12] {
            assert!(
                validate_bytes(&synthetic_wave(2, 16, Some(data_length)), MediaType::Wav).is_ok()
            );
        }
    }

    #[test]
    fn wave_incomplete_stereo_frame_is_rejected() {
        assert_media_mismatch(&synthetic_wave(2, 16, Some(1)), MediaType::Wav);
    }

    #[test]
    fn wave_malformed_padding_and_chunk_lengths_are_rejected() {
        let mut missing_padding = synthetic_wave(1, 8, Some(1));
        missing_padding.pop();
        rewrite_riff_length(&mut missing_padding);
        assert_media_mismatch(&missing_padding, MediaType::Wav);

        let mut forged_data_length = synthetic_wave(2, 16, Some(4));
        forged_data_length[40..44].copy_from_slice(&8_u32.to_le_bytes());
        assert_media_mismatch(&forged_data_length, MediaType::Wav);
    }

    #[test]
    fn magic_prefix_plus_arbitrary_text_is_rejected() {
        assert_media_mismatch(b"\x89PNG\r\n\x1a\nnot-a-png", MediaType::Png);
        assert_media_mismatch(b"OggSnot-an-ogg-page", MediaType::Ogg);
        assert_media_mismatch(b"RIFF\x10\0\0\0WAVEnot-a-wave", MediaType::Wav);
    }

    #[test]
    fn truncated_structures_are_rejected() {
        for (mut bytes, media_type) in [
            (synthetic_png(), MediaType::Png),
            (synthetic_ogg(0x06), MediaType::Ogg),
            (synthetic_wave(1, 8, Some(1)), MediaType::Wav),
        ] {
            bytes.pop();
            assert_media_mismatch(&bytes, media_type);
        }
    }

    #[test]
    fn forged_container_lengths_are_rejected() {
        let mut png = synthetic_png();
        png[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_media_mismatch(&png, MediaType::Png);

        let mut ogg = synthetic_ogg(0x06);
        ogg[27] = 254;
        assert_media_mismatch(&ogg, MediaType::Ogg);

        let mut wave = synthetic_wave(1, 8, Some(1));
        wave[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_media_mismatch(&wave, MediaType::Wav);
    }

    #[test]
    fn missing_terminal_chunks_and_data_are_rejected() {
        let mut png = synthetic_png();
        png.truncate(png.len() - 12);
        assert_media_mismatch(&png, MediaType::Png);

        assert_media_mismatch(&synthetic_ogg(0x02), MediaType::Ogg);
        assert_media_mismatch(&synthetic_wave(1, 8, None), MediaType::Wav);
    }

    #[test]
    fn checksum_corruption_is_rejected() {
        let mut png = synthetic_png();
        png[45] ^= 0x01;
        assert_media_mismatch(&png, MediaType::Png);

        let mut ogg = synthetic_ogg(0x06);
        let last = ogg.len() - 1;
        ogg[last] ^= 0x01;
        assert_media_mismatch(&ogg, MediaType::Ogg);
    }

    fn validate_bytes(bytes: &[u8], media_type: MediaType) -> Result<()> {
        let mut reader = HashingReader::new(Cursor::new(bytes));
        validate_media(&mut reader, bytes.len() as u64, media_type)?;
        if reader.bytes_read() == bytes.len() as u64 {
            Ok(())
        } else {
            Err(RecipeError::SourceMediaMismatch)
        }
    }

    fn assert_media_mismatch(bytes: &[u8], media_type: MediaType) {
        assert!(matches!(
            validate_bytes(bytes, media_type),
            Err(RecipeError::SourceMediaMismatch)
        ));
    }

    fn synthetic_png() -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&1_u32.to_be_bytes());
        ihdr.extend_from_slice(&1_u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        append_png_chunk(&mut bytes, b"IHDR", &ihdr);

        let scanline = [0_u8, 0x21, 0x43, 0x65, 0xff];
        let mut compressed = vec![0x78, 0x01, 0x01];
        let length = u16::try_from(scanline.len()).expect("small PNG scanline");
        compressed.extend_from_slice(&length.to_le_bytes());
        compressed.extend_from_slice(&(!length).to_le_bytes());
        compressed.extend_from_slice(&scanline);
        compressed.extend_from_slice(&adler32(&scanline).to_be_bytes());
        append_png_chunk(&mut bytes, b"IDAT", &compressed);
        append_png_chunk(&mut bytes, b"IEND", &[]);
        bytes
    }

    fn append_png_chunk(output: &mut Vec<u8>, chunk_type: &[u8; 4], payload: &[u8]) {
        output.extend_from_slice(
            &u32::try_from(payload.len())
                .expect("synthetic PNG chunk length")
                .to_be_bytes(),
        );
        output.extend_from_slice(chunk_type);
        output.extend_from_slice(payload);
        let mut crc = PngCrc::new();
        crc.update(chunk_type);
        crc.update(payload);
        output.extend_from_slice(&crc.finish().to_be_bytes());
    }

    fn adler32(bytes: &[u8]) -> u32 {
        const MODULUS: u32 = 65_521;
        let mut first = 1_u32;
        let mut second = 0_u32;
        for byte in bytes {
            first = (first + u32::from(*byte)) % MODULUS;
            second = (second + first) % MODULUS;
        }
        (second << 16) | first
    }

    fn synthetic_ogg(flags: u8) -> Vec<u8> {
        let payload = b"original-synthetic-ogg-packet";
        let mut page = vec![0_u8; 28];
        page[..4].copy_from_slice(b"OggS");
        page[5] = flags;
        page[14..18].copy_from_slice(&0x4531_0001_u32.to_le_bytes());
        page[26] = 1;
        page[27] = u8::try_from(payload.len()).expect("small Ogg packet");
        page.extend_from_slice(payload);
        let mut checksum = OggChecksum::new();
        checksum.update(&page);
        page[22..26].copy_from_slice(&checksum.finish().to_le_bytes());
        page
    }

    fn synthetic_wave(channels: u16, bits_per_sample: u16, data_length: Option<usize>) -> Vec<u8> {
        let bytes_per_sample = bits_per_sample / 8;
        let block_align = channels
            .checked_mul(bytes_per_sample)
            .expect("small synthetic WAVE block alignment");
        let sample_rate = 8_000_u32;
        let byte_rate = sample_rate
            .checked_mul(u32::from(block_align))
            .expect("small synthetic WAVE byte rate");
        let mut wave = b"RIFF\0\0\0\0WAVE".to_vec();
        wave.extend_from_slice(b"fmt ");
        wave.extend_from_slice(&16_u32.to_le_bytes());
        wave.extend_from_slice(&1_u16.to_le_bytes());
        wave.extend_from_slice(&channels.to_le_bytes());
        wave.extend_from_slice(&sample_rate.to_le_bytes());
        wave.extend_from_slice(&byte_rate.to_le_bytes());
        wave.extend_from_slice(&block_align.to_le_bytes());
        wave.extend_from_slice(&bits_per_sample.to_le_bytes());
        if let Some(data_length) = data_length {
            wave.extend_from_slice(b"data");
            wave.extend_from_slice(
                &u32::try_from(data_length)
                    .expect("small synthetic WAVE data length")
                    .to_le_bytes(),
            );
            wave.extend((0..data_length).map(|index| index as u8));
            if data_length % 2 != 0 {
                wave.push(0);
            }
        }
        rewrite_riff_length(&mut wave);
        wave
    }

    fn rewrite_riff_length(wave: &mut [u8]) {
        let riff_size = u32::try_from(wave.len() - 8).expect("small WAVE fixture");
        wave[4..8].copy_from_slice(&riff_size.to_le_bytes());
    }
}
