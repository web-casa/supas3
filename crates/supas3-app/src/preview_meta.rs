// SPDX-License-Identifier: AGPL-3.0-or-later
//! Best-effort, strictly bounded metadata parser for PDF, audio, and video
//! files from at most a 64 KiB head slice and 64 KiB tail slice.
//!
//! Every loop has an explicit upper bound and uses checked arithmetic. Any
//! field that cannot be read cleanly within the available head/tail window is
//! left `None` so the UI displays "Unknown" without downloading the full file
//! or guessing.

use crate::object_actions::MediaKind;
use supas3_core::commands::preview::ObjectSlice;

/// Lightweight metadata extracted from bounded head/tail bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaMetadata {
    pub kind: Option<MediaKind>,
    pub size: u64,
    pub content_type: Option<String>,
    pub format: Option<String>,
    pub duration_secs: Option<u64>,
    pub dimensions: Option<(u32, u32)>,
    pub pages: Option<u32>,
    pub title: Option<String>,
    pub author: Option<String>,
    pub sample_rate_hz: Option<u32>,
    pub channels: Option<u16>,
    pub bitrate_kbps: Option<u32>,
    pub partial_unavailable: bool,
}

/// Formats a duration in seconds as `m:ss` or `h:mm:ss`.
pub fn format_duration(total_secs: u64) -> String {
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

/// Parses lightweight metadata from a bounded [`ObjectSlice`]. Never panics and
/// never reads beyond `slice.head` and `slice.tail`.
pub fn inspect(name: &str, kind: MediaKind, slice: &ObjectSlice) -> MediaMetadata {
    let mut meta = MediaMetadata {
        kind: Some(kind),
        size: slice.size,
        content_type: slice.content_type.clone(),
        partial_unavailable: slice.partial_unavailable,
        ..Default::default()
    };
    if slice.partial_unavailable || slice.head.is_empty() {
        return meta;
    }
    let ext = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match kind {
        MediaKind::Pdf => parse_pdf(&slice.head, &slice.tail, &mut meta),
        MediaKind::Video => match ext.as_str() {
            "mp4" | "mov" | "m4v" => parse_mp4(&slice.head, &slice.tail, &mut meta),
            "webm" | "mkv" => parse_ebml(&slice.head, &ext, &mut meta),
            _ => {
                if looks_like_mp4(&slice.head) {
                    parse_mp4(&slice.head, &slice.tail, &mut meta);
                } else if slice.head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
                    parse_ebml(&slice.head, &ext, &mut meta);
                }
            }
        },
        MediaKind::Audio => match ext.as_str() {
            "wav" => parse_wav(&slice.head, &mut meta),
            "flac" => parse_flac(&slice.head, &mut meta),
            "mp3" => parse_mp3(&slice.head, &mut meta),
            "ogg" | "oga" | "opus" => parse_ogg(&slice.head, &slice.tail, &mut meta),
            "m4a" => parse_mp4(&slice.head, &slice.tail, &mut meta),
            _ => {}
        },
    }
    meta
}

// ---------------------------------------------------------------------------
// PDF
// ---------------------------------------------------------------------------

fn parse_pdf(head: &[u8], tail: &[u8], meta: &mut MediaMetadata) {
    if let Some(pos) = find_bytes(head, b"%PDF-", 1024) {
        let rest = &head[pos + 5..];
        let version: String = rest
            .iter()
            .take(8)
            .take_while(|&&b| b.is_ascii_digit() || b == b'.')
            .map(|&b| b as char)
            .collect();
        if !version.is_empty() {
            meta.format = Some(format!("PDF {version}"));
        }
    }
    if meta.format.is_none() && head.starts_with(b"%PDF") {
        meta.format = Some("PDF".into());
    }

    // Best-effort page count: scan for `/Type /Pages` dictionaries with `/Count N`
    // in tail first (typical trailer/root location) then head.
    let mut best_pages: Option<u32> = None;
    for slice in [tail, head] {
        if let Some(count) = scan_pdf_page_count(slice) {
            best_pages = Some(best_pages.map_or(count, |prev| prev.max(count)));
        }
    }
    meta.pages = best_pages;

    // Best-effort plain literal `/Title (...)` and `/Author (...)`.
    for slice in [tail, head] {
        if meta.title.is_none() {
            meta.title = scan_pdf_literal_field(slice, b"/Title");
        }
        if meta.author.is_none() {
            meta.author = scan_pdf_literal_field(slice, b"/Author");
        }
    }
}

fn scan_pdf_page_count(data: &[u8]) -> Option<u32> {
    const MAX_HITS: usize = 64;
    let mut best: Option<u32> = None;
    let mut offset = 0usize;
    for _ in 0..MAX_HITS {
        let Some(rel) = find_bytes(
            &data[offset..],
            b"/Pages",
            data.len().saturating_sub(offset),
        ) else {
            break;
        };
        let hit = offset + rel;
        offset = hit + 6;
        // Look within a bounded 256-byte window around `/Pages` for `/Count <digits>`.
        let win_start = hit.saturating_sub(128);
        let win_end = (hit + 192).min(data.len());
        let window = &data[win_start..win_end];
        if let Some(cpos) = find_bytes(window, b"/Count", window.len()) {
            let mut idx = cpos + 6;
            while idx < window.len() && window[idx].is_ascii_whitespace() {
                idx += 1;
            }
            let start = idx;
            while idx < window.len() && window[idx].is_ascii_digit() && idx - start < 9 {
                idx += 1;
            }
            if idx > start {
                if let Ok(text) = std::str::from_utf8(&window[start..idx]) {
                    if let Ok(n) = text.parse::<u32>() {
                        if n > 0 {
                            best = Some(best.map_or(n, |prev| prev.max(n)));
                        }
                    }
                }
            }
        }
        if offset >= data.len() {
            break;
        }
    }
    best
}

fn scan_pdf_literal_field(data: &[u8], key: &[u8]) -> Option<String> {
    let pos = find_bytes(data, key, data.len())?;
    let mut idx = pos + key.len();
    while idx < data.len() && data[idx].is_ascii_whitespace() {
        idx += 1;
    }
    if idx >= data.len() || data[idx] != b'(' {
        return None;
    }
    idx += 1;
    // Skip UTF-16 BOM strings cleanly rather than displaying garbled bytes.
    if idx + 2 <= data.len() && matches!(&data[idx..idx + 2], [0xFE, 0xFF] | [0xFF, 0xFE]) {
        return None;
    }
    let mut out = Vec::with_capacity(64);
    let mut depth = 1u32;
    let mut escaped = false;
    let max_end = (idx + 256).min(data.len());
    while idx < max_end {
        let b = data[idx];
        idx += 1;
        if escaped {
            escaped = false;
            match b {
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'(' | b')' | b'\\' => out.push(b),
                _ => {}
            }
            continue;
        }
        match b {
            b'\\' => escaped = true,
            b'(' => {
                depth += 1;
                out.push(b);
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                out.push(b);
            }
            _ => out.push(b),
        }
    }
    if depth != 0 || out.is_empty() {
        return None;
    }
    let text = String::from_utf8(out).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() && c != '\t') {
        return None;
    }
    Some(trimmed.to_string())
}

// ---------------------------------------------------------------------------
// MP4 / MOV / M4A (ISO BMFF)
// ---------------------------------------------------------------------------

fn looks_like_mp4(head: &[u8]) -> bool {
    head.len() >= 12 && &head[4..8] == b"ftyp"
}

fn parse_mp4(head: &[u8], tail: &[u8], meta: &mut MediaMetadata) {
    // Walk top-level boxes in head (bounded to 64 boxes).
    let mut offset = 0usize;
    for _ in 0..64 {
        let Some((box_type, header_len, total_len)) = read_mp4_box_header(head, offset) else {
            break;
        };
        let payload_start = offset + header_len;
        let payload_end = offset.saturating_add(total_len).min(head.len());
        if &box_type == b"ftyp" && payload_start + 4 <= payload_end {
            let brand = String::from_utf8_lossy(&head[payload_start..payload_start + 4])
                .trim()
                .to_string();
            if !brand.is_empty() && brand.is_ascii() {
                meta.format = Some(format!("ISO BMFF ({brand})"));
            }
        } else if &box_type == b"moov" {
            parse_mp4_moov(&head[payload_start..payload_end], meta);
        }
        if total_len == 0
            || offset
                .checked_add(total_len)
                .is_none_or(|next| next > head.len())
        {
            break;
        }
        offset += total_len;
    }

    // If moov was at the end of the file (faststart disabled), scan tail safely.
    if meta.duration_secs.is_none() && !tail.is_empty() {
        if let Some(moov_idx) = find_mp4_box_in_tail(tail, b"moov") {
            if let Some((_, header_len, total_len)) = read_mp4_box_header(tail, moov_idx) {
                let start = moov_idx + header_len;
                let end = moov_idx.saturating_add(total_len).min(tail.len());
                if start < end {
                    parse_mp4_moov(&tail[start..end], meta);
                }
            }
        }
    }
}

fn find_mp4_box_in_tail(tail: &[u8], needle: &[u8; 4]) -> Option<usize> {
    let mut search = 0usize;
    for _ in 0..32 {
        let rel = find_bytes(&tail[search..], needle, tail.len().saturating_sub(search))?;
        let type_pos = search + rel;
        search = type_pos + 4;
        if type_pos >= 4 {
            let start = type_pos - 4;
            if let Some((bt, header_len, total_len)) = read_mp4_box_header(tail, start) {
                if &bt == needle && total_len >= header_len && total_len <= tail.len() - start {
                    return Some(start);
                }
            }
        }
        if search >= tail.len() {
            break;
        }
    }
    None
}

fn read_mp4_box_header(buf: &[u8], offset: usize) -> Option<([u8; 4], usize, usize)> {
    if offset.checked_add(8)? > buf.len() {
        return None;
    }
    let size32 = u32::from_be_bytes(buf[offset..offset + 4].try_into().ok()?);
    let box_type: [u8; 4] = buf[offset + 4..offset + 8].try_into().ok()?;
    if size32 == 1 {
        if offset.checked_add(16)? > buf.len() {
            return None;
        }
        let size64 = u64::from_be_bytes(buf[offset + 8..offset + 16].try_into().ok()?);
        let total = usize::try_from(size64).ok()?;
        (total >= 16).then_some((box_type, 16, total))
    } else if size32 == 0 {
        Some((box_type, 8, buf.len() - offset))
    } else {
        let total = size32 as usize;
        (total >= 8).then_some((box_type, 8, total))
    }
}

fn parse_mp4_moov(moov: &[u8], meta: &mut MediaMetadata) {
    let mut offset = 0usize;
    for _ in 0..64 {
        let Some((box_type, header_len, total_len)) = read_mp4_box_header(moov, offset) else {
            break;
        };
        let start = offset + header_len;
        let end = offset.saturating_add(total_len).min(moov.len());
        if start <= end {
            let payload = &moov[start..end];
            if &box_type == b"mvhd" {
                parse_mp4_mvhd(payload, meta);
            } else if &box_type == b"trak" && meta.dimensions.is_none() {
                parse_mp4_trak(payload, meta);
            }
        }
        if total_len == 0
            || offset
                .checked_add(total_len)
                .is_none_or(|next| next >= moov.len())
        {
            break;
        }
        offset += total_len;
    }
}

fn parse_mp4_mvhd(payload: &[u8], meta: &mut MediaMetadata) {
    let Some(&version) = payload.first() else {
        return;
    };
    let (timescale, duration) = if version == 0 && payload.len() >= 20 {
        let ts = u32::from_be_bytes(payload[12..16].try_into().unwrap()) as u64;
        let dur = u32::from_be_bytes(payload[16..20].try_into().unwrap()) as u64;
        (ts, dur)
    } else if version == 1 && payload.len() >= 32 {
        let ts = u32::from_be_bytes(payload[20..24].try_into().unwrap()) as u64;
        let dur = u64::from_be_bytes(payload[24..32].try_into().unwrap());
        (ts, dur)
    } else {
        return;
    };
    if let Some(secs) = duration.checked_div(timescale) {
        meta.duration_secs = Some(secs);
    }
}

fn parse_mp4_trak(trak: &[u8], meta: &mut MediaMetadata) {
    let mut offset = 0usize;
    for _ in 0..32 {
        let Some((box_type, header_len, total_len)) = read_mp4_box_header(trak, offset) else {
            break;
        };
        let start = offset + header_len;
        let end = offset.saturating_add(total_len).min(trak.len());
        if &box_type == b"tkhd" && start < end {
            let p = &trak[start..end];
            let dims = match p.first().copied() {
                Some(0) if p.len() >= 84 => {
                    let w = u32::from_be_bytes(p[76..80].try_into().unwrap()) >> 16;
                    let h = u32::from_be_bytes(p[80..84].try_into().unwrap()) >> 16;
                    Some((w, h))
                }
                Some(1) if p.len() >= 96 => {
                    let w = u32::from_be_bytes(p[88..92].try_into().unwrap()) >> 16;
                    let h = u32::from_be_bytes(p[92..96].try_into().unwrap()) >> 16;
                    Some((w, h))
                }
                _ => None,
            };
            if let Some((w, h)) = dims {
                if w > 0 && h > 0 {
                    meta.dimensions = Some((w, h));
                    return;
                }
            }
        }
        if total_len == 0
            || offset
                .checked_add(total_len)
                .is_none_or(|next| next >= trak.len())
        {
            break;
        }
        offset += total_len;
    }
}

// ---------------------------------------------------------------------------
// WAV
// ---------------------------------------------------------------------------

fn parse_wav(head: &[u8], meta: &mut MediaMetadata) {
    if head.len() < 12 || &head[0..4] != b"RIFF" || &head[8..12] != b"WAVE" {
        return;
    }
    meta.format = Some("WAV".into());
    let mut offset = 12usize;
    let mut byte_rate: Option<u32> = None;
    let mut data_size: Option<u32> = None;
    for _ in 0..64 {
        if offset.checked_add(8).is_none_or(|end| end > head.len()) {
            break;
        }
        let id = &head[offset..offset + 4];
        let chunk_len = u32::from_le_bytes(head[offset + 4..offset + 8].try_into().unwrap());
        let start = offset + 8;
        if id == b"fmt " && start.checked_add(16).is_some_and(|end| end <= head.len()) {
            let channels = u16::from_le_bytes(head[start + 2..start + 4].try_into().unwrap());
            let sample_rate = u32::from_le_bytes(head[start + 4..start + 8].try_into().unwrap());
            let br = u32::from_le_bytes(head[start + 8..start + 12].try_into().unwrap());
            if channels > 0 {
                meta.channels = Some(channels);
            }
            if sample_rate > 0 {
                meta.sample_rate_hz = Some(sample_rate);
            }
            if br > 0 {
                byte_rate = Some(br);
                meta.bitrate_kbps = Some((br as u64 * 8 / 1000) as u32);
            }
        } else if id == b"data" {
            data_size = Some(chunk_len);
            break;
        }
        let padded = (chunk_len as usize).saturating_add((chunk_len as usize) & 1);
        let Some(next) = start.checked_add(padded) else {
            break;
        };
        if next > head.len() {
            break;
        }
        offset = next;
    }
    if let (Some(bytes), Some(br)) = (data_size, byte_rate) {
        if br > 0 {
            meta.duration_secs = Some(u64::from(bytes) / u64::from(br));
        }
    }
}

// ---------------------------------------------------------------------------
// FLAC
// ---------------------------------------------------------------------------

fn parse_flac(head: &[u8], meta: &mut MediaMetadata) {
    if head.len() < 42 || &head[0..4] != b"fLaC" {
        return;
    }
    meta.format = Some("FLAC".into());
    // First metadata block must be STREAMINFO (type 0) with length 34.
    let block_type = head[4] & 0x7F;
    let block_len = ((head[5] as usize) << 16) | ((head[6] as usize) << 8) | (head[7] as usize);
    if block_type != 0 || block_len < 34 || head.len() < 8 + 34 {
        return;
    }
    let si = &head[8..42];
    // Bytes 10..18 hold sample rate (20 bits), channels-1 (3 bits), bps-1 (5 bits),
    // total samples (36 bits).
    let sr = ((si[10] as u32) << 12) | ((si[11] as u32) << 4) | ((si[12] as u32) >> 4);
    let channels = (((si[12] >> 1) & 0x07) as u16) + 1;
    let total_samples = (((si[13] & 0x0F) as u64) << 32)
        | ((si[14] as u64) << 24)
        | ((si[15] as u64) << 16)
        | ((si[16] as u64) << 8)
        | (si[17] as u64);
    if sr > 0 {
        meta.sample_rate_hz = Some(sr);
        if total_samples > 0 {
            meta.duration_secs = Some(total_samples / u64::from(sr));
        }
    }
    meta.channels = Some(channels);
}

// ---------------------------------------------------------------------------
// MP3
// ---------------------------------------------------------------------------

fn parse_mp3(head: &[u8], meta: &mut MediaMetadata) {
    let mut start = 0usize;
    if head.len() >= 10 && &head[0..3] == b"ID3" {
        // Syncsafe 28-bit ID3v2 tag size.
        let tag_size = (((head[6] & 0x7F) as usize) << 21)
            | (((head[7] & 0x7F) as usize) << 14)
            | (((head[8] & 0x7F) as usize) << 7)
            | ((head[9] & 0x7F) as usize);
        start = 10usize.saturating_add(tag_size);
        meta.format = Some("MP3".into());
        if start >= head.len() {
            return;
        }
    }

    // Bounded scan for the first MPEG1 Layer III frame sync header.
    let limit = head.len().saturating_sub(4).min(start + 8192);
    let mut i = start;
    while i < limit {
        if head[i] == 0xFF && (head[i + 1] & 0xE0) == 0xE0 {
            let version_bits = (head[i + 1] >> 3) & 0x03;
            let layer_bits = (head[i + 1] >> 1) & 0x03;
            let bitrate_idx = (head[i + 2] >> 4) as usize;
            let sr_idx = ((head[i + 2] >> 2) & 0x03) as usize;
            let channel_mode = (head[i + 3] >> 6) & 0x03;
            // MPEG-1 (version_bits == 3), Layer III (layer_bits == 1).
            if version_bits == 3
                && layer_bits == 1
                && bitrate_idx > 0
                && bitrate_idx < 15
                && sr_idx < 3
            {
                const BITRATES: [u32; 15] = [
                    0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
                ];
                const SAMPLE_RATES: [u32; 3] = [44100, 48000, 32000];
                let bitrate = BITRATES[bitrate_idx];
                let sr = SAMPLE_RATES[sr_idx];
                let channels: u16 = if channel_mode == 3 { 1 } else { 2 };
                meta.format = Some("MP3".into());
                meta.bitrate_kbps = Some(bitrate);
                meta.sample_rate_hz = Some(sr);
                meta.channels = Some(channels);

                // Look for Xing/Info header right after side info for exact frame count.
                let side_info = if channels == 1 { 17 } else { 32 };
                let xing_pos = i + 4 + side_info;
                if xing_pos + 12 <= head.len()
                    && matches!(&head[xing_pos..xing_pos + 4], b"Xing" | b"Info")
                {
                    let flags =
                        u32::from_be_bytes(head[xing_pos + 4..xing_pos + 8].try_into().unwrap());
                    if (flags & 0x01) != 0 {
                        let frames = u32::from_be_bytes(
                            head[xing_pos + 8..xing_pos + 12].try_into().unwrap(),
                        );
                        meta.duration_secs = Some((u64::from(frames) * 1152) / u64::from(sr));
                    }
                }
                return;
            }
        }
        i += 1;
    }
}

// ---------------------------------------------------------------------------
// OGG (Vorbis / Opus)
// ---------------------------------------------------------------------------

fn parse_ogg(head: &[u8], tail: &[u8], meta: &mut MediaMetadata) {
    if head.len() < 28 || &head[0..4] != b"OggS" {
        return;
    }
    meta.format = Some("Ogg".into());
    if let Some(pos) = find_bytes(head, b"\x01vorbis", head.len().min(256)) {
        if pos + 16 <= head.len() {
            meta.format = Some("Ogg Vorbis".into());
            meta.channels = Some(u16::from(head[pos + 11]));
            let sr = u32::from_le_bytes(head[pos + 12..pos + 16].try_into().unwrap());
            if sr > 0 {
                meta.sample_rate_hz = Some(sr);
            }
        }
    } else if let Some(pos) = find_bytes(head, b"OpusHead", head.len().min(256)) {
        if pos + 16 <= head.len() {
            meta.format = Some("Ogg Opus".into());
            meta.channels = Some(u16::from(head[pos + 9]));
            meta.sample_rate_hz = Some(48_000);
        }
    }

    // Best-effort duration from the last valid OggS page granule position in tail (or head).
    let sample_rate = meta.sample_rate_hz.unwrap_or(0);
    if sample_rate > 0 {
        let search_buf = if !tail.is_empty() { tail } else { head };
        if let Some(granule) = last_ogg_granule(search_buf) {
            meta.duration_secs = Some(granule / u64::from(sample_rate));
        }
    }
}

fn last_ogg_granule(buf: &[u8]) -> Option<u64> {
    if buf.len() < 14 {
        return None;
    }
    // Reverse bounded scan for `OggS`.
    let mut i = buf.len() - 14;
    for _ in 0..buf.len().min(65_536) {
        if &buf[i..i + 4] == b"OggS" {
            let granule = i64::from_le_bytes(buf[i + 6..i + 14].try_into().ok()?);
            if granule > 0 {
                return Some(granule as u64);
            }
        }
        if i == 0 {
            break;
        }
        i -= 1;
    }
    None
}

// ---------------------------------------------------------------------------
// WebM / Matroska (EBML)
// ---------------------------------------------------------------------------

fn parse_ebml(head: &[u8], ext: &str, meta: &mut MediaMetadata) {
    if !head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return;
    }
    meta.format = Some(if ext == "webm" { "WebM" } else { "Matroska" }.into());
    // Best-effort PixelWidth (0xB0) and PixelHeight (0xBA) inside Tracks if present in head.
    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;
    if let Some(pos) = find_bytes(head, &[0x16, 0x54, 0xAE, 0x6B], head.len()) {
        // Scan a bounded window inside Tracks for Video element (0xE0) containing 0xB0 & 0xBA.
        let win = &head[pos..(pos + 4096).min(head.len())];
        if let Some(vpos) = find_ebml_video_dims(win) {
            width = Some(vpos.0);
            height = Some(vpos.1);
        }
    }
    if let (Some(w), Some(h)) = (width, height) {
        if w > 0 && h > 0 {
            meta.dimensions = Some((w, h));
        }
    }
    // Best-effort Info (0x1549A966) TimestampScale (0x2AD7B1) + Duration (0x4489).
    if let Some(pos) = find_bytes(head, &[0x15, 0x49, 0xA9, 0x66], head.len()) {
        let win = &head[pos..(pos + 2048).min(head.len())];
        if let Some(secs) = parse_ebml_info_duration(win) {
            meta.duration_secs = Some(secs);
        }
    }
}

fn read_vint_size(buf: &[u8], offset: usize) -> Option<(u64, usize)> {
    let first = *buf.get(offset)?;
    if first == 0 {
        return None;
    }
    let width = first.leading_zeros() as usize + 1;
    if width > 8 || offset + width > buf.len() {
        return None;
    }
    let mask = if width == 8 {
        0u8
    } else {
        (1u8 << (8 - width)) - 1
    };
    let mut val = u64::from(first & mask);
    for &b in &buf[offset + 1..offset + width] {
        val = (val << 8) | u64::from(b);
    }
    Some((val, width))
}

fn read_uint_be(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() || bytes.len() > 8 {
        return None;
    }
    let mut val = 0u64;
    for &b in bytes {
        val = (val << 8) | u64::from(b);
    }
    Some(val)
}

fn parse_ebml_info_duration(info: &[u8]) -> Option<u64> {
    let mut timescale_ns: u64 = 1_000_000; // Matroska default: 1ms
    if let Some(pos) = find_bytes(info, &[0x2A, 0xD7, 0xB1], info.len()) {
        if let Some((len, used)) = read_vint_size(info, pos + 3) {
            let start = pos + 3 + used;
            if let Some(end) = start.checked_add(len as usize) {
                if end <= info.len() {
                    if let Some(ts) = read_uint_be(&info[start..end]) {
                        if ts > 0 {
                            timescale_ns = ts;
                        }
                    }
                }
            }
        }
    }
    let dpos = find_bytes(info, &[0x44, 0x89], info.len())?;
    let (len, used) = read_vint_size(info, dpos + 2)?;
    let start = dpos + 2 + used;
    let dur = match len {
        4 if start + 4 <= info.len() => {
            f64::from(f32::from_be_bytes(info[start..start + 4].try_into().ok()?))
        }
        8 if start + 8 <= info.len() => f64::from_be_bytes(info[start..start + 8].try_into().ok()?),
        _ => return None,
    };
    if !dur.is_finite() || dur < 0.0 {
        return None;
    }
    let secs = (dur * (timescale_ns as f64) / 1_000_000_000.0).floor();
    (secs.is_finite() && secs >= 0.0 && secs <= u64::MAX as f64).then_some(secs as u64)
}

fn find_ebml_video_dims(tracks: &[u8]) -> Option<(u32, u32)> {
    let mut offset = 0usize;
    for _ in 0..32 {
        let rel = find_bytes(
            &tracks[offset..],
            &[0xE0],
            tracks.len().saturating_sub(offset),
        )?;
        let pos = offset + rel;
        offset = pos + 1;
        if let Some((vlen, used)) = read_vint_size(tracks, pos + 1) {
            let start = pos + 1 + used;
            let end = start
                .saturating_add(vlen.min(256) as usize)
                .min(tracks.len());
            if start < end {
                let mut cur = start;
                let mut w = None;
                let mut h = None;
                for _ in 0..32 {
                    if cur + 2 > end {
                        break;
                    }
                    let id = tracks[cur];
                    let Some((elen, eused)) = read_vint_size(tracks, cur + 1) else {
                        break;
                    };
                    let val_start = cur + 1 + eused;
                    let Some(val_end) = val_start.checked_add(elen as usize) else {
                        break;
                    };
                    if val_end > end {
                        break;
                    }
                    if id == 0xB0 {
                        w = read_uint_be(&tracks[val_start..val_end])
                            .and_then(|v| u32::try_from(v).ok());
                    } else if id == 0xBA {
                        h = read_uint_be(&tracks[val_start..val_end])
                            .and_then(|v| u32::try_from(v).ok());
                    }
                    cur = val_end;
                }
                if let (Some(w), Some(h)) = (w, h) {
                    if w > 0 && h > 0 && w <= 32_768 && h <= 32_768 {
                        return Some((w, h));
                    }
                }
            }
        }
        if offset >= tracks.len() {
            break;
        }
    }
    None
}

fn find_bytes(haystack: &[u8], needle: &[u8], limit: usize) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let slice = &haystack[..haystack.len().min(limit)];
    slice.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::{format_duration, inspect};
    use crate::object_actions::MediaKind;
    use supas3_core::commands::preview::ObjectSlice;

    fn slice(head: Vec<u8>, tail: Vec<u8>, size: u64) -> ObjectSlice {
        ObjectSlice {
            size,
            content_type: None,
            etag: Some("\"e1\"".into()),
            tail_offset: size.saturating_sub(tail.len() as u64),
            head,
            tail,
            partial_unavailable: false,
        }
    }

    #[test]
    fn pdf_parses_version_pages_title_and_author() {
        let head = b"%PDF-1.7\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n".to_vec();
        let tail = b"2 0 obj << /Type /Pages /Count 42 >> endobj\n3 0 obj << /Title (Annual Report \\(2026\\)) /Author (Ada Lovelace) >> endobj\n%%EOF".to_vec();
        let meta = inspect("report.pdf", MediaKind::Pdf, &slice(head, tail, 500_000));
        assert_eq!(meta.format.as_deref(), Some("PDF 1.7"));
        assert_eq!(meta.pages, Some(42));
        assert_eq!(meta.title.as_deref(), Some("Annual Report (2026)"));
        assert_eq!(meta.author.as_deref(), Some("Ada Lovelace"));
    }

    fn mp4_box(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(payload);
        out
    }

    fn sample_moov(timescale: u32, duration: u32, width: u32, height: u32) -> Vec<u8> {
        let mut mvhd = vec![0u8; 24];
        mvhd[12..16].copy_from_slice(&timescale.to_be_bytes());
        mvhd[16..20].copy_from_slice(&duration.to_be_bytes());
        let mut tkhd = vec![0u8; 84];
        tkhd[76..80].copy_from_slice(&(width << 16).to_be_bytes());
        tkhd[80..84].copy_from_slice(&(height << 16).to_be_bytes());
        let trak = mp4_box(b"trak", &mp4_box(b"tkhd", &tkhd));
        let mut moov_body = mp4_box(b"mvhd", &mvhd);
        moov_body.extend_from_slice(&trak);
        mp4_box(b"moov", &moov_body)
    }

    #[test]
    fn mp4_parses_moov_in_head_or_tail_and_returns_unknown_when_missing() {
        let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isommp41");
        let moov = sample_moov(1000, 125_000, 1920, 1080);

        // 1. moov in head (faststart).
        let mut head = ftyp.clone();
        head.extend_from_slice(&moov);
        let meta = inspect(
            "clip.mp4",
            MediaKind::Video,
            &slice(head, vec![], 5_000_000),
        );
        assert_eq!(meta.format.as_deref(), Some("ISO BMFF (isom)"));
        assert_eq!(meta.duration_secs, Some(125));
        assert_eq!(meta.dimensions, Some((1920, 1080)));
        assert_eq!(format_duration(125), "2:05");

        // 2. moov in tail.
        let meta_tail = inspect(
            "clip.mp4",
            MediaKind::Video,
            &slice(ftyp.clone(), moov, 5_000_000),
        );
        assert_eq!(meta_tail.duration_secs, Some(125));
        assert_eq!(meta_tail.dimensions, Some((1920, 1080)));

        // 3. moov outside both head and tail -> duration & dimensions stay None ("Unknown").
        let meta_missing = inspect(
            "huge.mp4",
            MediaKind::Video,
            &slice(ftyp, vec![0u8; 1024], 5_000_000_000),
        );
        assert_eq!(meta_missing.format.as_deref(), Some("ISO BMFF (isom)"));
        assert_eq!(meta_missing.duration_secs, None);
        assert_eq!(meta_missing.dimensions, None);
    }

    #[test]
    fn wav_and_flac_headers_parse_accurately() {
        // Minimal 44-byte WAV header: 2ch, 48000 Hz, 16-bit PCM (192000 B/s), 10s data.
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&1_920_036u32.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&192_000u32.to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&1_920_000u32.to_le_bytes());

        let meta = inspect(
            "sound.wav",
            MediaKind::Audio,
            &slice(wav, vec![], 1_920_044),
        );
        assert_eq!(meta.format.as_deref(), Some("WAV"));
        assert_eq!(meta.channels, Some(2));
        assert_eq!(meta.sample_rate_hz, Some(48_000));
        assert_eq!(meta.duration_secs, Some(10));

        // Minimal FLAC STREAMINFO: 44100 Hz, 2ch, 441000 samples (10s).
        let mut flac = vec![0u8; 42];
        flac[0..4].copy_from_slice(b"fLaC");
        flac[4] = 0x80; // last block, type 0 (STREAMINFO)
        flac[7] = 34; // length 34
        let sr: u32 = 44100;
        let samples: u64 = 441_000;
        flac[18] = (sr >> 12) as u8;
        flac[19] = (sr >> 4) as u8;
        flac[20] = (((sr & 0x0F) as u8) << 4) | ((2 - 1) << 1); // 2 channels
        flac[21] = ((samples >> 32) & 0x0F) as u8;
        flac[22..26].copy_from_slice(&(samples as u32).to_be_bytes());

        let fmeta = inspect(
            "track.flac",
            MediaKind::Audio,
            &slice(flac, vec![], 500_000),
        );
        assert_eq!(fmeta.format.as_deref(), Some("FLAC"));
        assert_eq!(fmeta.sample_rate_hz, Some(44100));
        assert_eq!(fmeta.channels, Some(2));
        assert_eq!(fmeta.duration_secs, Some(10));
    }

    #[test]
    fn partial_unavailable_or_corrupt_bytes_never_panic_and_report_unknown() {
        let mut bad = slice(vec![0xFF; 512], vec![0x00; 512], 10_000);
        bad.partial_unavailable = true;
        let meta = inspect("broken.mp4", MediaKind::Video, &bad);
        assert!(meta.partial_unavailable);
        assert_eq!(meta.duration_secs, None);
        assert_eq!(meta.dimensions, None);

        // Corrupt non-partial buffers for every kind never panic.
        let junk = slice(
            vec![0xFF, 0xFB, 0x00, 0x00, 0x1A, 0x45, 0xDF, 0xA3],
            vec![0xFF; 32],
            100,
        );
        for (name, kind) in [
            ("a.pdf", MediaKind::Pdf),
            ("b.mp4", MediaKind::Video),
            ("c.webm", MediaKind::Video),
            ("d.mp3", MediaKind::Audio),
            ("e.ogg", MediaKind::Audio),
            ("f.wav", MediaKind::Audio),
            ("g.flac", MediaKind::Audio),
        ] {
            let _ = inspect(name, kind, &junk);
        }
    }
}
