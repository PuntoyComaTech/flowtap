//! A minimal ISO-BMFF reader: duration and video size of an mp4, without ffprobe.

/// What flowtap needs to know about a clip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mp4Info {
    pub duration_s: f64,
    /// Width and height of the first track with a non-zero size (the video track).
    pub width: u32,
    pub height: u32,
}

fn boxes(data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        if pos + 8 > data.len() {
            return None;
        }
        let size32 = u32::from_be_bytes(data[pos..pos + 4].try_into().ok()?) as usize;
        let kind: [u8; 4] = data[pos + 4..pos + 8].try_into().ok()?;
        let (header, size) = match size32 {
            1 => {
                if pos + 16 > data.len() {
                    return None;
                }
                (
                    16,
                    usize::try_from(u64::from_be_bytes(data[pos + 8..pos + 16].try_into().ok()?))
                        .ok()?,
                )
            }
            0 => (8, data.len() - pos),
            n => (8, n),
        };
        if size < header || pos + size > data.len() {
            return None;
        }
        let body = &data[pos + header..pos + size];
        pos += size;
        Some((kind, body))
    })
}

fn find(data: &[u8], kind: [u8; 4]) -> Option<&[u8]> {
    boxes(data).find(|(k, _)| *k == kind).map(|(_, b)| b)
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// Read duration and size from mp4 bytes; `None` when there is no readable `moov`.
#[must_use]
pub fn read(data: &[u8]) -> Option<Mp4Info> {
    let moov = find(data, *b"moov")?;
    let mvhd = find(moov, *b"mvhd")?;
    let version = *mvhd.first()?;
    let (timescale, duration) = if version == 1 {
        (be32(mvhd, 20)?, be64(mvhd, 24)?)
    } else {
        (be32(mvhd, 12)?, u64::from(be32(mvhd, 16)?))
    };
    if timescale == 0 {
        return None;
    }
    let mut width = 0;
    let mut height = 0;
    for (kind, trak) in boxes(moov) {
        if &kind != b"trak" {
            continue;
        }
        let Some(tkhd) = find(trak, *b"tkhd") else {
            continue;
        };
        let off = if tkhd.first() == Some(&1) { 88 } else { 76 };
        let w = be32(tkhd, off).unwrap_or(0) >> 16;
        let h = be32(tkhd, off + 4).unwrap_or(0) >> 16;
        if w > 0 && h > 0 {
            width = w;
            height = h;
            break;
        }
    }
    Some(Mp4Info {
        // Durations are far below 2^52 time units; the f64 is exact.
        #[allow(clippy::cast_precision_loss)]
        duration_s: duration as f64 / f64::from(timescale),
        width,
        height,
    })
}

/// Walk top-level boxes by offset. Skip media payloads and reject truncated files.
/// Only the movie metadata is buffered, up to 16 MiB for a short clip.
pub fn read_file(path: &std::path::Path) -> std::io::Result<Option<Mp4Info>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let mut pos = 0;
    let mut info = None;
    let mut media = false;
    while pos < len {
        if len - pos < 8 {
            return Ok(None);
        }
        f.seek(SeekFrom::Start(pos))?;
        let mut h = [0; 8];
        f.read_exact(&mut h)?;
        let (header, size) = match be32(&h, 0) {
            Some(0) => (8, len - pos),
            Some(1) if len - pos >= 16 => {
                let mut extended = [0; 8];
                f.read_exact(&mut extended)?;
                (16, u64::from_be_bytes(extended))
            }
            Some(n) => (8, u64::from(n)),
            None => return Ok(None),
        };
        if size < header || size > len - pos {
            return Ok(None);
        }
        match &h[4..] {
            b"moov" => {
                let Ok(n) = u32::try_from(size - header + 8) else {
                    return Ok(None);
                };
                if n > 16 * 1024 * 1024 {
                    return Ok(None);
                }
                let mut buf = vec![0; n as usize];
                buf[..4].copy_from_slice(&n.to_be_bytes());
                buf[4..8].copy_from_slice(b"moov");
                f.read_exact(&mut buf[8..])?;
                info = read(&buf);
            }
            b"mdat" if size > header => media = true,
            _ => {}
        }
        pos += size;
    }
    Ok(info.filter(|i| media && i.width > 0 && i.height > 0 && i.duration_s > 0.0))
}

#[cfg(test)]
pub(crate) fn synth(duration_ms: u32, width: u32, height: u32) -> Vec<u8> {
    fn bx(kind: [u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = u32::try_from(body.len() + 8)
            .unwrap()
            .to_be_bytes()
            .to_vec();
        v.extend_from_slice(&kind);
        v.extend_from_slice(body);
        v
    }
    let mut mvhd = vec![0u8; 100];
    mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
    mvhd[16..20].copy_from_slice(&duration_ms.to_be_bytes());
    let mut tkhd = vec![0u8; 84];
    tkhd[76..80].copy_from_slice(&(width << 16).to_be_bytes());
    tkhd[80..84].copy_from_slice(&(height << 16).to_be_bytes());
    let trak = bx(*b"trak", &bx(*b"tkhd", &tkhd));
    let mut moov_body = bx(*b"mvhd", &mvhd);
    moov_body.extend(trak);
    let mut file = bx(*b"ftyp", b"isom\0\0\0\0");
    file.extend(bx(*b"moov", &moov_body));
    file.extend(bx(*b"mdat", &[0u8; 16]));
    file
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_duration_and_size() {
        let f = synth(8040, 360, 640);
        let info = read(&f).unwrap();
        assert!((info.duration_s - 8.04).abs() < 1e-9);
        assert_eq!((info.width, info.height), (360, 640));
    }

    #[test]
    fn streamed_video_requires_complete_media() {
        let f = tempfile::NamedTempFile::new().unwrap();
        let bytes = synth(4000, 360, 640);
        for data in [
            &bytes[..0],
            &bytes[..bytes.len() - 1],
            &bytes[..bytes.len() - 24],
        ] {
            std::fs::write(f.path(), data).unwrap();
            assert!(read_file(f.path()).unwrap().is_none());
        }
        std::fs::write(f.path(), &bytes).unwrap();
        assert_eq!(read_file(f.path()).unwrap().unwrap().width, 360);
        assert_eq!(
            crate::ledger::path_sha256(f.path()).unwrap(),
            crate::ledger::file_sha256(&bytes)
        );
    }

    #[test]
    fn garbage_is_none() {
        assert!(read(b"not an mp4 at all").is_none());
        assert!(read(&[]).is_none());
    }
}
