//! Audio container magic-byte validation and lightweight header duration sniffing
//! for OpenAI-compatible `/v1/audio/transcriptions`.
//!
//! Platform performs ZERO decoding or transcoding; this module only inspects container
//! magic bytes, allowlisted extensions/MIMEs, and lightweight container headers.

use std::fmt;

/// Hard single-file upload limit for `POST /v1/audio/transcriptions` (25 MiB).
pub const MAX_AUDIO_TRANSCRIPTION_BYTES: u64 = 25 * 1024 * 1024;

/// The 9 OpenAI-compatible STT audio containers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SttAudioContainer {
    Flac,
    Mp3,
    Mp4,
    Mpeg,
    Mpga,
    M4a,
    Ogg,
    Wav,
    Webm,
}

impl SttAudioContainer {
    pub const ALL: &'static [Self] = &[
        Self::Flac,
        Self::Mp3,
        Self::Mp4,
        Self::Mpeg,
        Self::Mpga,
        Self::M4a,
        Self::Ogg,
        Self::Wav,
        Self::Webm,
    ];

    pub const fn as_extension(self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::Mp3 => "mp3",
            Self::Mp4 => "mp4",
            Self::Mpeg => "mpeg",
            Self::Mpga => "mpga",
            Self::M4a => "m4a",
            Self::Ogg => "ogg",
            Self::Wav => "wav",
            Self::Webm => "webm",
        }
    }

    pub const fn canonical_mime(self) -> &'static str {
        match self {
            Self::Flac => "audio/flac",
            Self::Mp3 | Self::Mpeg | Self::Mpga => "audio/mpeg",
            Self::Mp4 | Self::M4a => "audio/mp4",
            Self::Ogg => "audio/ogg",
            Self::Wav => "audio/wav",
            Self::Webm => "audio/webm",
        }
    }

    fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "flac" => Some(Self::Flac),
            "mp3" => Some(Self::Mp3),
            "mp4" => Some(Self::Mp4),
            "mpeg" => Some(Self::Mpeg),
            "mpga" => Some(Self::Mpga),
            "m4a" => Some(Self::M4a),
            "ogg" => Some(Self::Ogg),
            "wav" => Some(Self::Wav),
            "webm" => Some(Self::Webm),
            _ => None,
        }
    }

    fn family(self) -> ContainerFamily {
        match self {
            Self::Flac => ContainerFamily::Flac,
            Self::Mp3 | Self::Mpeg | Self::Mpga => ContainerFamily::MpegAudio,
            Self::Mp4 | Self::M4a => ContainerFamily::IsoBmff,
            Self::Ogg => ContainerFamily::Ogg,
            Self::Wav => ContainerFamily::Wav,
            Self::Webm => ContainerFamily::Webm,
        }
    }
}

impl fmt::Display for SttAudioContainer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_extension())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerFamily {
    Flac,
    MpegAudio,
    IsoBmff,
    Ogg,
    Wav,
    Webm,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SniffedAudio {
    pub container: SttAudioContainer,
    pub sniffed_mime: &'static str,
    pub estimated_duration_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AudioSniffError {
    #[error("audio file must not be empty")]
    EmptyFile,
    #[error("audio file exceeds maximum size of {max_bytes} bytes")]
    PayloadTooLarge { max_bytes: u64 },
    #[error(
        "unsupported audio file extension '.{extension}'; supported formats: flac, mp3, mp4, mpeg, mpga, m4a, ogg, wav, webm"
    )]
    UnsupportedExtension { extension: String },
    #[error(
        "unsupported audio Content-Type '{mime}'; supported formats: flac, mp3, mp4, mpeg, mpga, m4a, ogg, wav, webm"
    )]
    UnsupportedMime { mime: String },
    #[error(
        "unrecognized or unsupported audio container magic bytes; supported formats: flac, mp3, mp4, mpeg, mpga, m4a, ogg, wav, webm"
    )]
    UnrecognizedMagic,
    #[error("audio file content ({sniffed}) does not match declared {source_kind} '{declared}'")]
    ContainerMismatch {
        sniffed: &'static str,
        source_kind: &'static str,
        declared: String,
    },
}

fn base_mime(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

fn filename_extension(filename: Option<&str>) -> Option<String> {
    let raw = filename?.trim();
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let (_, ext) = base.rsplit_once('.')?;
    let trimmed = ext.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_ascii_lowercase())
    }
}

fn mime_family(mime: &str) -> Option<ContainerFamily> {
    match mime {
        "audio/flac" | "audio/x-flac" => Some(ContainerFamily::Flac),
        "audio/mpeg" | "audio/mp3" | "audio/mpga" | "audio/x-mpeg" | "video/mpeg" => {
            Some(ContainerFamily::MpegAudio)
        }
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" | "video/mp4" => Some(ContainerFamily::IsoBmff),
        "audio/ogg" | "application/ogg" | "audio/opus" => Some(ContainerFamily::Ogg),
        "audio/wav" | "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => Some(ContainerFamily::Wav),
        "audio/webm" | "video/webm" => Some(ContainerFamily::Webm),
        _ => None,
    }
}

fn is_wav_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE"
}

fn is_flac_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(b"fLaC")
}

fn is_ogg_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(b"OggS")
}

fn is_webm_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3])
}

fn is_isobmff_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[4..8] == b"ftyp"
}

fn is_mpeg_audio_magic(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"ID3") && bytes.len() >= 10 {
        return true;
    }
    // MPEG-1/2/2.5 Layer I/II/III frame sync:
    // 11 sync bits = 1, version != 01 (reserved), layer != 00 (excludes ADTS AAC), bitrate != 1111, sample_rate != 11
    if bytes.len() >= 4
        && bytes[0] == 0xFF
        && (bytes[1] & 0xE0) == 0xE0
        && (bytes[1] & 0x18) != 0x08
        && (bytes[1] & 0x06) != 0x00
        && (bytes[2] & 0xF0) != 0xF0
        && (bytes[2] & 0x0C) != 0x0C
    {
        return true;
    }
    false
}

fn sniff_family(bytes: &[u8]) -> Option<ContainerFamily> {
    if is_wav_magic(bytes) {
        Some(ContainerFamily::Wav)
    } else if is_flac_magic(bytes) {
        Some(ContainerFamily::Flac)
    } else if is_ogg_magic(bytes) {
        Some(ContainerFamily::Ogg)
    } else if is_webm_magic(bytes) {
        Some(ContainerFamily::Webm)
    } else if is_isobmff_magic(bytes) {
        Some(ContainerFamily::IsoBmff)
    } else if is_mpeg_audio_magic(bytes) {
        Some(ContainerFamily::MpegAudio)
    } else {
        None
    }
}

/// Validates file size, extension/MIME allowlists, and container magic bytes, and
/// performs lightweight header duration sniffing.
pub fn validate_and_sniff_audio(
    filename: Option<&str>,
    declared_mime: Option<&str>,
    head_bytes: &[u8],
    tail_bytes: Option<&[u8]>,
    total_size_bytes: u64,
) -> Result<SniffedAudio, AudioSniffError> {
    if total_size_bytes == 0 {
        return Err(AudioSniffError::EmptyFile);
    }
    if total_size_bytes > MAX_AUDIO_TRANSCRIPTION_BYTES {
        return Err(AudioSniffError::PayloadTooLarge {
            max_bytes: MAX_AUDIO_TRANSCRIPTION_BYTES,
        });
    }

    let ext = filename_extension(filename);
    let ext_container = match ext.as_deref() {
        Some(e) => match SttAudioContainer::from_extension(e) {
            Some(c) => Some(c),
            None => {
                return Err(AudioSniffError::UnsupportedExtension {
                    extension: e.to_owned(),
                });
            }
        },
        None => None,
    };

    let normalized_mime = declared_mime
        .map(base_mime)
        .filter(|m| !m.is_empty() && m != "application/octet-stream");
    let declared_family = match normalized_mime.as_deref() {
        Some(m) => match mime_family(m) {
            Some(f) => Some((m, f)),
            None => {
                return Err(AudioSniffError::UnsupportedMime { mime: m.to_owned() });
            }
        },
        None => None,
    };

    let detected_family = sniff_family(head_bytes).ok_or(AudioSniffError::UnrecognizedMagic)?;

    let container = match detected_family {
        ContainerFamily::Flac => SttAudioContainer::Flac,
        ContainerFamily::Wav => SttAudioContainer::Wav,
        ContainerFamily::Ogg => SttAudioContainer::Ogg,
        ContainerFamily::Webm => SttAudioContainer::Webm,
        ContainerFamily::IsoBmff => {
            if let Some(ext_c @ (SttAudioContainer::Mp4 | SttAudioContainer::M4a)) = ext_container {
                ext_c
            } else if head_bytes.len() >= 12 && matches!(&head_bytes[8..12], b"M4A " | b"M4B ") {
                SttAudioContainer::M4a
            } else if normalized_mime
                .as_deref()
                .is_some_and(|m| m == "audio/m4a" || m == "audio/x-m4a")
            {
                SttAudioContainer::M4a
            } else {
                SttAudioContainer::Mp4
            }
        }
        ContainerFamily::MpegAudio => match ext_container {
            Some(
                ext_c
                @ (SttAudioContainer::Mp3 | SttAudioContainer::Mpeg | SttAudioContainer::Mpga),
            ) => ext_c,
            _ => SttAudioContainer::Mp3,
        },
    };

    if let Some(ext_c) = ext_container
        && ext_c.family() != detected_family
    {
        return Err(AudioSniffError::ContainerMismatch {
            sniffed: container.as_extension(),
            source_kind: "extension",
            declared: ext.unwrap_or_default(),
        });
    }

    if let Some((mime_str, mime_fam)) = declared_family {
        // Note: audio/opus can live inside either Ogg or WebM containers.
        let opus_in_webm = mime_str == "audio/opus" && detected_family == ContainerFamily::Webm;
        if mime_fam != detected_family && !opus_in_webm {
            return Err(AudioSniffError::ContainerMismatch {
                sniffed: container.as_extension(),
                source_kind: "Content-Type",
                declared: mime_str.to_owned(),
            });
        }
    }

    let estimated_duration_ms =
        sniff_audio_duration_ms_with_tail(head_bytes, tail_bytes, total_size_bytes);

    Ok(SniffedAudio {
        container,
        sniffed_mime: container.canonical_mime(),
        estimated_duration_ms,
    })
}

/// Lightweight header-only duration sniffer returning integer milliseconds.
pub fn sniff_audio_duration_ms(bytes: &[u8], total_size_bytes: u64) -> Option<i64> {
    sniff_audio_duration_ms_with_tail(bytes, None, total_size_bytes)
}

/// Lightweight header-only duration sniffer that accepts a head slice and an optional tail slice
/// (used when streaming large files to disk without buffering the full payload in RAM).
pub fn sniff_audio_duration_ms_with_tail(
    head: &[u8],
    tail: Option<&[u8]>,
    total_size_bytes: u64,
) -> Option<i64> {
    let family = sniff_family(head)?;
    let ms = match family {
        ContainerFamily::Wav => sniff_wav_duration_ms(head),
        ContainerFamily::Flac => sniff_flac_duration_ms(head),
        ContainerFamily::Ogg => sniff_ogg_duration_ms(head, tail.unwrap_or(head)),
        ContainerFamily::MpegAudio => sniff_mp3_duration_ms(head, total_size_bytes),
        ContainerFamily::IsoBmff => {
            sniff_mp4_duration_ms(head).or_else(|| tail.and_then(sniff_mp4_duration_ms))
        }
        ContainerFamily::Webm => sniff_webm_duration_ms(head),
    }?;
    (ms > 0).then_some(ms)
}

fn sniff_wav_duration_ms(bytes: &[u8]) -> Option<i64> {
    if !is_wav_magic(bytes) {
        return None;
    }
    let mut offset = 12usize;
    let mut byte_rate: Option<u32> = None;
    let mut data_size: Option<u32> = None;

    while offset + 8 <= bytes.len() {
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().ok()?);
        let payload_start = offset + 8;

        if chunk_id == b"fmt " && payload_start + 16 <= bytes.len() {
            let channels = u16::from_le_bytes(
                bytes[payload_start + 2..payload_start + 4]
                    .try_into()
                    .ok()?,
            );
            let sample_rate = u32::from_le_bytes(
                bytes[payload_start + 4..payload_start + 8]
                    .try_into()
                    .ok()?,
            );
            let declared_byte_rate = u32::from_le_bytes(
                bytes[payload_start + 8..payload_start + 12]
                    .try_into()
                    .ok()?,
            );
            let bits_per_sample = u16::from_le_bytes(
                bytes[payload_start + 14..payload_start + 16]
                    .try_into()
                    .ok()?,
            );
            let computed = u32::from(channels)
                .checked_mul(sample_rate)
                .and_then(|v| v.checked_mul(u32::from(bits_per_sample) / 8));
            byte_rate = if declared_byte_rate > 0 {
                Some(declared_byte_rate)
            } else {
                computed.filter(|&v| v > 0)
            };
        } else if chunk_id == b"data" {
            data_size = Some(chunk_size);
            if byte_rate.is_some() {
                break;
            }
        }

        let padded = (chunk_size as usize).saturating_add((chunk_size as usize) & 1);
        offset = payload_start.checked_add(padded)?;
    }

    let br = u64::from(byte_rate.filter(|&v| v > 0)?);
    let ds = u64::from(data_size?);
    let ms = ds.saturating_mul(1000) / br;
    i64::try_from(ms).ok()
}

fn sniff_flac_duration_ms(bytes: &[u8]) -> Option<i64> {
    if !is_flac_magic(bytes) || bytes.len() < 42 {
        return None;
    }
    let block_type = bytes[4] & 0x7F;
    let block_len = ((bytes[5] as usize) << 16) | ((bytes[6] as usize) << 8) | (bytes[7] as usize);
    if block_type != 0 || block_len < 34 || bytes.len() < 8 + 18 {
        return None;
    }
    let si = &bytes[8..8 + 18];
    // STREAMINFO bytes 10..18: 20 bits sample_rate, 3 bits channels-1, 5 bits bps-1, 36 bits total_samples
    let sample_rate =
        ((u64::from(si[10])) << 12) | ((u64::from(si[11])) << 4) | ((u64::from(si[12])) >> 4);
    if sample_rate == 0 {
        return None;
    }
    let total_samples = ((u64::from(si[13] & 0x0F)) << 32)
        | ((u64::from(si[14])) << 24)
        | ((u64::from(si[15])) << 16)
        | ((u64::from(si[16])) << 8)
        | u64::from(si[17]);
    if total_samples == 0 {
        return None;
    }
    let ms = total_samples.saturating_mul(1000) / sample_rate;
    i64::try_from(ms).ok()
}

fn sniff_ogg_duration_ms(head: &[u8], tail: &[u8]) -> Option<i64> {
    if !is_ogg_magic(head) || head.len() < 28 {
        return None;
    }
    let seg_count = head[26] as usize;
    let payload_start = 27 + seg_count;
    if payload_start >= head.len() {
        return None;
    }
    let payload = &head[payload_start..];

    let (sample_rate, pre_skip): (u64, u64) =
        if payload.starts_with(b"OpusHead") && payload.len() >= 12 {
            let skip = u16::from_le_bytes(payload[10..12].try_into().ok()?);
            (48_000, u64::from(skip))
        } else if payload.starts_with(b"\x01vorbis") && payload.len() >= 16 {
            let sr = u32::from_le_bytes(payload[12..16].try_into().ok()?);
            (u64::from(sr), 0)
        } else {
            return None;
        };

    if sample_rate == 0 {
        return None;
    }

    // Search backwards in `tail` for the last valid OggS page with non-negative granule position.
    let mut last_granule: Option<u64> = None;
    if tail.len() >= 14 {
        for i in (0..=tail.len() - 14).rev() {
            if &tail[i..i + 4] == b"OggS" && tail[i + 4] == 0 {
                let granule = i64::from_le_bytes(tail[i + 6..i + 14].try_into().ok()?);
                if granule > 0 {
                    last_granule = Some(granule as u64);
                    break;
                }
            }
        }
    }

    let granule = last_granule?;
    let effective = granule.saturating_sub(pre_skip);
    let ms = effective.saturating_mul(1000) / sample_rate;
    i64::try_from(ms).ok()
}

fn sniff_mp3_duration_ms(bytes: &[u8], total_size_bytes: u64) -> Option<i64> {
    let mut offset = 0usize;
    if bytes.starts_with(b"ID3") && bytes.len() >= 10 {
        let tag_size = ((bytes[6] as usize & 0x7F) << 21)
            | ((bytes[7] as usize & 0x7F) << 14)
            | ((bytes[8] as usize & 0x7F) << 7)
            | (bytes[9] as usize & 0x7F);
        let footer = if (bytes[5] & 0x10) != 0 { 10 } else { 0 };
        offset = 10 + tag_size + footer;
    }

    // Find first valid MPEG audio frame header within head buffer.
    let search_end = bytes.len().saturating_sub(4);
    let mut frame_pos = None;
    while offset <= search_end {
        if bytes[offset] == 0xFF
            && (bytes[offset + 1] & 0xE0) == 0xE0
            && (bytes[offset + 1] & 0x18) != 0x08
            && (bytes[offset + 1] & 0x06) != 0x00
            && (bytes[offset + 2] & 0xF0) != 0xF0
            && (bytes[offset + 2] & 0x0C) != 0x0C
        {
            frame_pos = Some(offset);
            break;
        }
        offset += 1;
    }
    let pos = frame_pos?;
    let h1 = bytes[pos + 1];
    let h2 = bytes[pos + 2];
    let h3 = bytes[pos + 3];

    let version_bits = (h1 >> 3) & 0x03; // 3 = MPEG1, 2 = MPEG2, 0 = MPEG2.5
    let layer_bits = (h1 >> 1) & 0x03; // 3 = Layer1, 2 = Layer2, 1 = Layer3
    let bitrate_idx = ((h2 >> 4) & 0x0F) as usize;
    let sr_idx = ((h2 >> 2) & 0x03) as usize;
    let channel_mode = (h3 >> 6) & 0x03; // 3 = mono

    let sample_rate: u64 = match (version_bits, sr_idx) {
        (3, 0) => 44_100,
        (3, 1) => 48_000,
        (3, 2) => 32_000,
        (2, 0) => 22_050,
        (2, 1) => 24_000,
        (2, 2) => 16_000,
        (0, 0) => 11_025,
        (0, 1) => 12_000,
        (0, 2) => 8_000,
        _ => return None,
    };

    let samples_per_frame: u64 = match (version_bits, layer_bits) {
        (_, 3) => 384,
        (_, 2) => 1152,
        (3, 1) => 1152,
        (_, 1) => 576,
        _ => return None,
    };

    // Check Xing / Info VBR header inside Layer III frame
    if layer_bits == 1 {
        let side_info_len = match (version_bits == 3, channel_mode == 3) {
            (true, true) => 17,
            (true, false) => 32,
            (false, true) => 9,
            (false, false) => 17,
        };
        let xing_pos = pos + 4 + side_info_len;
        if xing_pos + 12 <= bytes.len()
            && (&bytes[xing_pos..xing_pos + 4] == b"Xing"
                || &bytes[xing_pos..xing_pos + 4] == b"Info")
        {
            let flags = u32::from_be_bytes(bytes[xing_pos + 4..xing_pos + 8].try_into().ok()?);
            if (flags & 0x01) != 0 {
                let frames =
                    u32::from_be_bytes(bytes[xing_pos + 8..xing_pos + 12].try_into().ok()?);
                if frames > 0 {
                    let ms = u64::from(frames)
                        .saturating_mul(samples_per_frame)
                        .saturating_mul(1000)
                        / sample_rate;
                    return i64::try_from(ms).ok();
                }
            }
        }
        // Check VBRI header at offset +36 from frame start
        let vbri_pos = pos + 36;
        if vbri_pos + 18 <= bytes.len() && &bytes[vbri_pos..vbri_pos + 4] == b"VBRI" {
            let frames = u32::from_be_bytes(bytes[vbri_pos + 14..vbri_pos + 18].try_into().ok()?);
            if frames > 0 {
                let ms = u64::from(frames)
                    .saturating_mul(samples_per_frame)
                    .saturating_mul(1000)
                    / sample_rate;
                return i64::try_from(ms).ok();
            }
        }
    }

    // Fallback: CBR bitrate estimate using total_size_bytes
    let bitrate_kbps: u64 = match (version_bits == 3, layer_bits) {
        (true, 1) => [
            0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
        ][bitrate_idx],
        (true, 2) => [
            0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 0,
        ][bitrate_idx],
        (true, 3) => [
            0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448, 0,
        ][bitrate_idx],
        (false, 1) | (false, 2) => [
            0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
        ][bitrate_idx],
        (false, 3) => [
            0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256, 0,
        ][bitrate_idx],
        _ => 0,
    };
    if bitrate_kbps == 0 {
        return None;
    }
    let audio_bytes = total_size_bytes.saturating_sub(pos as u64);
    let ms = audio_bytes.saturating_mul(8) / bitrate_kbps;
    i64::try_from(ms).ok()
}

fn sniff_mp4_duration_ms(bytes: &[u8]) -> Option<i64> {
    // Walk top-level boxes looking for `moov`, or scan directly for `mvhd` if `tail` starts mid-box.
    let mut offset = 0usize;
    while offset + 8 <= bytes.len() {
        let size32 = u32::from_be_bytes(bytes[offset..offset + 4].try_into().ok()?);
        let box_type = &bytes[offset + 4..offset + 8];
        let (header_len, box_size) = if size32 == 1 {
            if offset + 16 > bytes.len() {
                break;
            }
            let size64 = u64::from_be_bytes(bytes[offset + 8..offset + 16].try_into().ok()?);
            (16usize, usize::try_from(size64).ok()?)
        } else if size32 == 0 {
            (8usize, bytes.len() - offset)
        } else {
            (8usize, size32 as usize)
        };
        if box_size < header_len {
            break;
        }
        if box_type == b"moov" {
            let end = offset.saturating_add(box_size).min(bytes.len());
            if let Some(ms) = parse_moov_for_mvhd(&bytes[offset + header_len..end]) {
                return Some(ms);
            }
        }
        let Some(next) = offset.checked_add(box_size) else {
            break;
        };
        offset = next;
    }

    // Fallback scan for `mvhd` signature inside a tail slice where `moov` started earlier.
    for i in 0..bytes.len().saturating_sub(32) {
        if &bytes[i + 4..i + 8] == b"mvhd"
            && let Some(ms) = parse_mvhd_box(&bytes[i..])
        {
            return Some(ms);
        }
    }
    None
}

fn parse_moov_for_mvhd(moov_payload: &[u8]) -> Option<i64> {
    let mut offset = 0usize;
    while offset + 8 <= moov_payload.len() {
        let size = u32::from_be_bytes(moov_payload[offset..offset + 4].try_into().ok()?) as usize;
        if size < 8 {
            return None;
        }
        if &moov_payload[offset + 4..offset + 8] == b"mvhd" {
            return parse_mvhd_box(&moov_payload[offset..]);
        }
        offset = offset.checked_add(size)?;
    }
    None
}

fn parse_mvhd_box(box_bytes: &[u8]) -> Option<i64> {
    if box_bytes.len() < 28 || &box_bytes[4..8] != b"mvhd" {
        return None;
    }
    let version = box_bytes[8];
    match version {
        0 => {
            if box_bytes.len() < 28 {
                return None;
            }
            let timescale = u32::from_be_bytes(box_bytes[20..24].try_into().ok()?);
            let duration = u32::from_be_bytes(box_bytes[24..28].try_into().ok()?);
            if timescale == 0 || duration == 0 {
                return None;
            }
            let ms = u64::from(duration).saturating_mul(1000) / u64::from(timescale);
            i64::try_from(ms).ok()
        }
        1 => {
            if box_bytes.len() < 40 {
                return None;
            }
            let timescale = u32::from_be_bytes(box_bytes[28..32].try_into().ok()?);
            let duration = u64::from_be_bytes(box_bytes[32..40].try_into().ok()?);
            if timescale == 0 || duration == 0 {
                return None;
            }
            let ms = duration.saturating_mul(1000) / u64::from(timescale);
            i64::try_from(ms).ok()
        }
        _ => None,
    }
}

fn read_ebml_id(bytes: &[u8], pos: usize) -> Option<(u32, usize)> {
    let first = *bytes.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 4 || pos + len > bytes.len() {
        return None;
    }
    let mut val = 0u32;
    for b in &bytes[pos..pos + len] {
        val = (val << 8) | u32::from(*b);
    }
    Some((val, len))
}

fn read_ebml_size(bytes: &[u8], pos: usize) -> Option<(Option<u64>, usize)> {
    let first = *bytes.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || pos + len > bytes.len() {
        return None;
    }
    let mask = if len == 8 { 0 } else { (1u8 << (8 - len)) - 1 };
    let mut val = u64::from(first & mask);
    let mut all_ones = (first & mask) == mask;
    for &b in &bytes[pos + 1..pos + len] {
        val = (val << 8) | u64::from(b);
        if b != 0xFF {
            all_ones = false;
        }
    }
    Some(((!all_ones).then_some(val), len))
}

fn sniff_webm_duration_ms(bytes: &[u8]) -> Option<i64> {
    if !is_webm_magic(bytes) {
        return None;
    }
    let mut pos = 0usize;
    while pos < bytes.len() {
        let (id, id_len) = read_ebml_id(bytes, pos)?;
        let (size_opt, sz_len) = read_ebml_size(bytes, pos + id_len)?;
        let data_start = pos + id_len + sz_len;
        if id == 0x1853_8067 {
            // Segment
            let seg_end = size_opt
                .and_then(|s| usize::try_from(s).ok())
                .map_or(bytes.len(), |s| {
                    data_start.saturating_add(s).min(bytes.len())
                });
            return parse_webm_segment_info(&bytes[data_start..seg_end]);
        }
        let size = usize::try_from(size_opt?).ok()?;
        pos = data_start.checked_add(size)?;
    }
    None
}

fn parse_webm_segment_info(seg: &[u8]) -> Option<i64> {
    let mut pos = 0usize;
    while pos < seg.len() {
        let (id, id_len) = read_ebml_id(seg, pos)?;
        let (size_opt, sz_len) = read_ebml_size(seg, pos + id_len)?;
        let data_start = pos + id_len + sz_len;
        let size = size_opt
            .and_then(|s| usize::try_from(s).ok())
            .unwrap_or_else(|| seg.len().saturating_sub(data_start));
        let data_end = data_start.saturating_add(size).min(seg.len());
        if id == 0x1549_A966 {
            // Info element
            return parse_webm_info(&seg[data_start..data_end]);
        }
        if data_end <= pos {
            break;
        }
        pos = data_end;
    }
    None
}

fn parse_webm_info(info: &[u8]) -> Option<i64> {
    let mut pos = 0usize;
    let mut timecode_scale_ns: u64 = 1_000_000; // EBML spec default: 1ms
    let mut duration_ticks: Option<f64> = None;

    while pos < info.len() {
        let (id, id_len) = read_ebml_id(info, pos)?;
        let (size_opt, sz_len) = read_ebml_size(info, pos + id_len)?;
        let data_start = pos + id_len + sz_len;
        let size = usize::try_from(size_opt?).ok()?;
        let data_end = data_start.checked_add(size)?;
        if data_end > info.len() {
            break;
        }
        let data = &info[data_start..data_end];
        if id == 0x002A_D7B1 && !data.is_empty() && data.len() <= 8 {
            let mut val = 0u64;
            for &b in data {
                val = (val << 8) | u64::from(b);
            }
            if val > 0 {
                timecode_scale_ns = val;
            }
        } else if id == 0x4489 {
            duration_ticks = match data.len() {
                4 => Some(f64::from(f32::from_be_bytes(data.try_into().ok()?))),
                8 => Some(f64::from_be_bytes(data.try_into().ok()?)),
                _ => None,
            };
        }
        pos = data_end;
    }

    let ticks = duration_ticks?;
    if !ticks.is_finite() || ticks <= 0.0 {
        return None;
    }
    let ms = (ticks * (timecode_scale_ns as f64) / 1_000_000.0).round();
    if ms.is_finite() && ms > 0.0 {
        Some(ms as i64)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_wav(duration_ms: u32) -> Vec<u8> {
        let sample_rate: u32 = 16_000;
        let channels: u16 = 1;
        let bits_per_sample: u16 = 16;
        let byte_rate: u32 = sample_rate * u32::from(channels) * u32::from(bits_per_sample) / 8;
        let data_bytes: u32 = (u64::from(byte_rate) * u64::from(duration_ms) / 1000) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&(channels * bits_per_sample / 8).to_le_bytes());
        out.extend_from_slice(&bits_per_sample.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        out.extend_from_slice(&[0u8; 16]);
        out
    }

    fn sample_flac(sample_rate: u32, total_samples: u64) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"fLaC");
        out.push(0x80); // last metadata block, type 0 = STREAMINFO
        out.extend_from_slice(&[0x00, 0x00, 34]); // length 34
        let mut si = [0u8; 34];
        si[10] = ((sample_rate >> 12) & 0xFF) as u8;
        si[11] = ((sample_rate >> 4) & 0xFF) as u8;
        si[12] = (((sample_rate & 0x0F) << 4) as u8) | 0x01; // channels=1, bps=16
        si[13] = 0xF0 | (((total_samples >> 32) & 0x0F) as u8);
        si[14] = ((total_samples >> 24) & 0xFF) as u8;
        si[15] = ((total_samples >> 16) & 0xFF) as u8;
        si[16] = ((total_samples >> 8) & 0xFF) as u8;
        si[17] = (total_samples & 0xFF) as u8;
        out.extend_from_slice(&si);
        out
    }

    fn sample_ogg_opus(duration_ms: u64) -> Vec<u8> {
        let pre_skip: u16 = 312;
        let granule: i64 = (duration_ms * 48_000 / 1000) as i64 + i64::from(pre_skip);
        let mut out = Vec::new();
        // Page 1: OpusHead
        out.extend_from_slice(b"OggS");
        out.push(0); // version
        out.push(0x02); // BOS
        out.extend_from_slice(&0i64.to_le_bytes()); // granule 0
        out.extend_from_slice(&1u32.to_le_bytes()); // serial
        out.extend_from_slice(&0u32.to_le_bytes()); // page seq
        out.extend_from_slice(&0u32.to_le_bytes()); // crc
        out.push(1); // 1 segment
        out.push(19); // OpusHead len
        out.extend_from_slice(b"OpusHead");
        out.push(1); // version
        out.push(1); // channels
        out.extend_from_slice(&pre_skip.to_le_bytes());
        out.extend_from_slice(&48_000u32.to_le_bytes());
        out.extend_from_slice(&[0u8; 3]);
        // Page 2: EOS with final granule
        out.extend_from_slice(b"OggS");
        out.push(0);
        out.push(0x04); // EOS
        out.extend_from_slice(&granule.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.push(0);
        out
    }

    fn sample_mp3_cbr_128k(total_bytes: u64) -> (Vec<u8>, u64) {
        // MPEG-1 Layer III, 128 kbps (idx 9 -> 0x90), 44100 Hz (idx 0), stereo
        let bytes = vec![0xFF, 0xFB, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00];
        (bytes, total_bytes)
    }

    fn sample_mp4_m4a(brand: &[u8; 4], timescale: u32, duration_units: u32) -> Vec<u8> {
        let mut out = Vec::new();
        // ftyp box (16 bytes)
        out.extend_from_slice(&16u32.to_be_bytes());
        out.extend_from_slice(b"ftyp");
        out.extend_from_slice(brand);
        out.extend_from_slice(&0u32.to_be_bytes());
        // mvhd v0 box (32 bytes)
        let mut mvhd = Vec::new();
        mvhd.extend_from_slice(&32u32.to_be_bytes());
        mvhd.extend_from_slice(b"mvhd");
        mvhd.extend_from_slice(&[0u8; 4]); // version 0 + flags
        mvhd.extend_from_slice(&[0u8; 8]); // creation + modification
        mvhd.extend_from_slice(&timescale.to_be_bytes());
        mvhd.extend_from_slice(&duration_units.to_be_bytes());
        mvhd.extend_from_slice(&[0u8; 4]); // padding
        // moov box wrapping mvhd
        out.extend_from_slice(&(8 + mvhd.len() as u32).to_be_bytes());
        out.extend_from_slice(b"moov");
        out.extend_from_slice(&mvhd);
        out
    }

    fn sample_webm(duration_ms: f64) -> Vec<u8> {
        let mut info_body = Vec::new();
        // TimecodeScale (0x2AD7B1) = 1_000_000 (3 bytes: 0x0F4240)
        info_body.extend_from_slice(&[0x2A, 0xD7, 0xB1, 0x83, 0x0F, 0x42, 0x40]);
        // Duration (0x4489) as f64 (8 bytes)
        info_body.extend_from_slice(&[0x44, 0x89, 0x88]);
        info_body.extend_from_slice(&duration_ms.to_be_bytes());

        let mut info_elem = vec![0x15, 0x49, 0xA9, 0x66, (0x80 | info_body.len() as u8)];
        info_elem.extend_from_slice(&info_body);

        let mut out = Vec::new();
        // EBML header (empty 0-byte body)
        out.extend_from_slice(&[0x1A, 0x45, 0xDF, 0xA3, 0x80]);
        // Segment (0x18538067)
        out.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, (0x80 | info_elem.len() as u8)]);
        out.extend_from_slice(&info_elem);
        out
    }

    #[test]
    fn all_nine_openai_containers_and_duration_sniffers_work() {
        // 1. wav
        let wav = sample_wav(3500);
        let r = validate_and_sniff_audio(
            Some("clip.wav"),
            Some("audio/wav"),
            &wav,
            None,
            wav.len() as u64,
        )
        .unwrap();
        assert_eq!(r.container, SttAudioContainer::Wav);
        assert_eq!(r.sniffed_mime, "audio/wav");
        assert_eq!(r.estimated_duration_ms, Some(3500));

        // 2. flac
        let flac = sample_flac(44_100, 44_100 * 4);
        let r = validate_and_sniff_audio(
            Some("clip.flac"),
            Some("audio/flac"),
            &flac,
            None,
            flac.len() as u64,
        )
        .unwrap();
        assert_eq!(r.container, SttAudioContainer::Flac);
        assert_eq!(r.sniffed_mime, "audio/flac");
        assert_eq!(r.estimated_duration_ms, Some(4000));

        // 3. ogg
        let ogg = sample_ogg_opus(5250);
        let r = validate_and_sniff_audio(
            Some("clip.ogg"),
            Some("audio/ogg"),
            &ogg,
            None,
            ogg.len() as u64,
        )
        .unwrap();
        assert_eq!(r.container, SttAudioContainer::Ogg);
        assert_eq!(r.sniffed_mime, "audio/ogg");
        assert_eq!(r.estimated_duration_ms, Some(5250));

        // 4. mp3
        let (mp3, mp3_size) = sample_mp3_cbr_128k(16_000 * 10); // 10s at 128kbps = 160_000 bytes
        let r =
            validate_and_sniff_audio(Some("clip.mp3"), Some("audio/mpeg"), &mp3, None, mp3_size)
                .unwrap();
        assert_eq!(r.container, SttAudioContainer::Mp3);
        assert_eq!(r.sniffed_mime, "audio/mpeg");
        assert_eq!(r.estimated_duration_ms, Some(10_000));

        // 5. mpeg
        let r =
            validate_and_sniff_audio(Some("clip.mpeg"), Some("audio/mpeg"), &mp3, None, mp3_size)
                .unwrap();
        assert_eq!(r.container, SttAudioContainer::Mpeg);
        assert_eq!(r.sniffed_mime, "audio/mpeg");

        // 6. mpga
        let r =
            validate_and_sniff_audio(Some("clip.mpga"), Some("audio/mpeg"), &mp3, None, mp3_size)
                .unwrap();
        assert_eq!(r.container, SttAudioContainer::Mpga);
        assert_eq!(r.sniffed_mime, "audio/mpeg");

        // 7. mp4
        let mp4 = sample_mp4_m4a(b"isom", 1000, 7200);
        let r = validate_and_sniff_audio(
            Some("clip.mp4"),
            Some("audio/mp4"),
            &mp4,
            None,
            mp4.len() as u64,
        )
        .unwrap();
        assert_eq!(r.container, SttAudioContainer::Mp4);
        assert_eq!(r.sniffed_mime, "audio/mp4");
        assert_eq!(r.estimated_duration_ms, Some(7200));

        // 8. m4a
        let m4a = sample_mp4_m4a(b"M4A ", 44_100, 44_100 * 6);
        let r = validate_and_sniff_audio(
            Some("clip.m4a"),
            Some("audio/m4a"),
            &m4a,
            None,
            m4a.len() as u64,
        )
        .unwrap();
        assert_eq!(r.container, SttAudioContainer::M4a);
        assert_eq!(r.sniffed_mime, "audio/mp4");
        assert_eq!(r.estimated_duration_ms, Some(6000));

        // 9. webm
        let webm = sample_webm(8123.0);
        let r = validate_and_sniff_audio(
            Some("clip.webm"),
            Some("audio/webm"),
            &webm,
            None,
            webm.len() as u64,
        )
        .unwrap();
        assert_eq!(r.container, SttAudioContainer::Webm);
        assert_eq!(r.sniffed_mime, "audio/webm");
        assert_eq!(r.estimated_duration_ms, Some(8123));

        // 10. mp4 with moov in tail slice (non-fast-start)
        let ftyp_only = &mp4[..16];
        let moov_tail = &mp4[16..];
        let r = validate_and_sniff_audio(
            Some("tail.mp4"),
            Some("video/mp4"),
            ftyp_only,
            Some(moov_tail),
            10_000_000,
        )
        .unwrap();
        assert_eq!(r.container, SttAudioContainer::Mp4);
        assert_eq!(r.estimated_duration_ms, Some(7200));
    }

    #[test]
    fn rejects_invalid_magic_mismatched_mime_and_oversized_files() {
        // Non-audio bytes
        assert!(matches!(
            validate_and_sniff_audio(
                Some("bad.wav"),
                Some("audio/wav"),
                b"hello world!",
                None,
                12
            ),
            Err(AudioSniffError::UnrecognizedMagic)
        ));
        // ADTS AAC must not pass as MP3
        assert!(matches!(
            validate_and_sniff_audio(
                Some("bad.mp3"),
                Some("audio/mpeg"),
                &[0xFF, 0xF1, 0x50, 0x80],
                None,
                4
            ),
            Err(AudioSniffError::UnrecognizedMagic)
        ));
        // Mismatched MIME vs magic
        let flac = sample_flac(44_100, 44_100);
        assert!(matches!(
            validate_and_sniff_audio(
                Some("clip.flac"),
                Some("audio/wav"),
                &flac,
                None,
                flac.len() as u64
            ),
            Err(AudioSniffError::ContainerMismatch { .. })
        ));
        // Exact 25 MB accepted, 25 MB + 1 rejected
        let wav = sample_wav(1000);
        assert!(
            validate_and_sniff_audio(
                Some("ok.wav"),
                None,
                &wav,
                None,
                MAX_AUDIO_TRANSCRIPTION_BYTES
            )
            .is_ok()
        );
        assert!(matches!(
            validate_and_sniff_audio(
                Some("big.wav"),
                None,
                &wav,
                None,
                MAX_AUDIO_TRANSCRIPTION_BYTES + 1
            ),
            Err(AudioSniffError::PayloadTooLarge { .. })
        ));
    }
}
