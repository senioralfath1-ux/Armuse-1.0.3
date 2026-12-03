use lofty::file::FileType;
use serde_json::{json, Value};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub const FMT_VERSION: u32 = 2;
const MAX_MOOV: u64 = 64 * 1024 * 1024;

struct Mp4Box<'a> {
    box_type: &'a str,
    start: usize,
    end: usize,
}

fn iter_boxes(buf: &[u8], start: usize, end: usize) -> Vec<Mp4Box<'_>> {
    let mut out = Vec::new();
    let mut p = start;
    while p + 8 <= end && p + 8 <= buf.len() {
        let raw_size = u32::from_be_bytes([buf[p], buf[p + 1], buf[p + 2], buf[p + 3]]) as u64;
        let box_type = std::str::from_utf8(&buf[p + 4..p + 8]).unwrap_or("");
        let (size, head) = if raw_size == 1 {
            if p + 16 > end || p + 16 > buf.len() {
                break;
            }
            let s = u64::from_be_bytes([
                buf[p + 8],
                buf[p + 9],
                buf[p + 10],
                buf[p + 11],
                buf[p + 12],
                buf[p + 13],
                buf[p + 14],
                buf[p + 15],
            ]);
            (s, 16usize)
        } else if raw_size == 0 {
            ((end - p) as u64, 8usize)
        } else {
            (raw_size, 8usize)
        };
        if size < head as u64 || (p as u64 + size) > end as u64 {
            break;
        }
        let box_end = p + size as usize;
        out.push(Mp4Box {
            box_type,
            start: p + head,
            end: box_end,
        });
        p = box_end;
    }
    out
}

fn find_child<'a>(buf: &'a [u8], start: usize, end: usize, target: &str) -> Option<Mp4Box<'a>> {
    iter_boxes(buf, start, end)
        .into_iter()
        .find(|b| b.box_type == target)
}

fn read_moov(path: &Path) -> Option<Vec<u8>> {
    let mut file = File::open(path).ok()?;
    let file_size = file.metadata().ok()?.len();
    let mut pos: u64 = 0;
    let mut hdr = [0u8; 16];
    while pos + 8 <= file_size {
        file.seek(SeekFrom::Start(pos)).ok()?;
        let to_read = (file_size - pos).min(16) as usize;
        file.read_exact(&mut hdr[..to_read]).ok()?;
        let raw_len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let box_type = std::str::from_utf8(&hdr[4..8]).unwrap_or("");
        let (len, head) = if raw_len == 1 {
            if to_read < 16 {
                return None;
            }
            let l = u64::from_be_bytes([
                hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
            ]);
            (l, 16u64)
        } else if raw_len == 0 {
            (file_size - pos, 8u64)
        } else {
            (raw_len, 8u64)
        };
        if len < head {
            return None;
        }
        if box_type == "moov" {
            let n = len - head;
            if n == 0 || n > MAX_MOOV {
                return None;
            }
            let mut buf = vec![0u8; n as usize];
            file.seek(SeekFrom::Start(pos + head)).ok()?;
            file.read_exact(&mut buf).ok()?;
            return Some(buf);
        }
        pos += len;
    }
    None
}

struct Mp4AudioTrack {
    timescale: u32,
    entry: Option<String>,
    dec3: Option<Vec<u8>>,
    alac_bit_depth: Option<u8>,
}

fn audio_track_info(moov: &[u8]) -> Option<Mp4AudioTrack> {
    for trak in iter_boxes(moov, 0, moov.len()) {
        if trak.box_type != "trak" {
            continue;
        }
        let Some(mdia) = find_child(moov, trak.start, trak.end, "mdia") else {
            continue;
        };
        let Some(hdlr) = find_child(moov, mdia.start, mdia.end, "hdlr") else {
            continue;
        };
        if hdlr.start + 12 > moov.len() || &moov[hdlr.start + 8..hdlr.start + 12] != b"soun" {
            continue;
        }

        let mut info = Mp4AudioTrack {
            timescale: 0,
            entry: None,
            dec3: None,
            alac_bit_depth: None,
        };
        if let Some(mdhd) = find_child(moov, mdia.start, mdia.end, "mdhd") {
            let off = mdhd.start + if moov[mdhd.start] == 1 { 20 } else { 12 };
            if off + 4 <= mdhd.end {
                info.timescale =
                    u32::from_be_bytes([moov[off], moov[off + 1], moov[off + 2], moov[off + 3]]);
            }
        }
        if let Some(minf) = find_child(moov, mdia.start, mdia.end, "minf") {
            if let Some(stbl) = find_child(moov, minf.start, minf.end, "stbl") {
                if let Some(stsd) = find_child(moov, stbl.start, stbl.end, "stsd") {
                    if stsd.start + 8 <= stsd.end {
                        if let Some(entry) = iter_boxes(moov, stsd.start + 8, stsd.end).into_iter().next() {
                            info.entry = Some(entry.box_type.to_string());
                            if entry.start + 28 <= entry.end {
                                for c in iter_boxes(moov, entry.start + 28, entry.end) {
                                    if c.box_type == "dec3" {
                                        info.dec3 = Some(moov[c.start..c.end].to_vec());
                                    } else if c.box_type == "alac" && c.start + 10 <= c.end {
                                        // ALAC magic cookie: 4-byte fullbox + 4-byte frameLength + 1-byte compat + 1-byte bitDepth
                                        let bd = moov[c.start + 9];
                                        if bd == 16 || bd == 20 || bd == 24 || bd == 32 {
                                            info.alac_bit_depth = Some(bd);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        return Some(info);
    }
    None
}

#[derive(Debug, PartialEq)]
pub struct Dec3Info {
    pub joc: bool,
    pub complexity: u8,
}

pub fn parse_dec3(b: &[u8]) -> Option<Dec3Info> {
    let total = b.len() * 8;
    let mut pos: usize = 0;
    let read = |n: usize, pos: &mut usize| -> u32 {
        let mut v: u32 = 0;
        for _ in 0..n {
            let bit = (b[*pos >> 3] >> (7 - (*pos & 7))) & 1;
            v = (v << 1) | (bit as u32);
            *pos += 1;
        }
        v
    };

    if total < 40 {
        return None;
    }
    read(13, &mut pos); // data_rate
    let subs = read(3, &mut pos) + 1;
    for _ in 0..subs {
        if pos + 24 > total {
            return None;
        }
        read(19, &mut pos); // fscod..reserved (2+5+1+1+3+3+1+3)
        let dep = read(4, &mut pos);
        read(if dep > 0 { 9 } else { 1 }, &mut pos);
    }
    if pos + 8 > total {
        return Some(Dec3Info {
            joc: false,
            complexity: 0,
        });
    }
    read(7, &mut pos);
    if read(1, &mut pos) == 0 {
        return Some(Dec3Info {
            joc: false,
            complexity: 0,
        });
    }
    let complexity = if pos + 8 <= total {
        read(8, &mut pos) as u8
    } else {
        0
    };
    Some(Dec3Info {
        joc: true,
        complexity,
    })
}

pub fn norm_codec(file_type: Option<FileType>, ext: &str, mp4_entry: Option<&str>) -> String {
    if let Some(entry) = mp4_entry {
        match entry {
            "alac" => return "ALAC".to_string(),
            "ec-3" => return "E-AC-3".to_string(),
            "ac-3" => return "AC-3".to_string(),
            "mp4a" => return "AAC".to_string(),
            _ => {}
        }
    }
    match file_type {
        Some(FileType::Mpeg) => "MP3".to_string(),
        Some(FileType::Aac) => "AAC".to_string(),
        Some(FileType::Flac) => "FLAC".to_string(),
        Some(FileType::Opus) => "Opus".to_string(),
        Some(FileType::Vorbis) => "Vorbis".to_string(),
        Some(FileType::Wav) => "WAV".to_string(),
        Some(FileType::Mp4) => "AAC".to_string(),
        Some(other) => format!("{:?}", other),
        None => match ext {
            ".mp3" => "MP3",
            ".flac" => "FLAC",
            ".m4a" | ".aac" => "AAC",
            ".opus" => "Opus",
            ".ogg" | ".oga" => "Vorbis",
            ".wav" => "WAV",
            _ => "",
        }
        .to_string(),
    }
}

pub fn extract_format(
    path: &Path,
    file_type: Option<FileType>,
    props: Option<&lofty::properties::FileProperties>,
) -> Value {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| format!(".{}", s.to_lowercase()))
        .unwrap_or_default();

    let is_mp4 = matches!(ext.as_str(), ".m4a" | ".mp4" | ".m4b");
    let mp4_info = if is_mp4 {
        read_moov(path).and_then(|m| audio_track_info(&m))
    } else {
        None
    };

    let entry_str = mp4_info.as_ref().and_then(|i| i.entry.as_deref());
    let mut codec = norm_codec(file_type, &ext, entry_str);
    let mut lossless = matches!(
        codec.as_str(),
        "FLAC" | "ALAC" | "WAV" | "PCM"
    );

    let mut sample_rate = props.and_then(|p| p.sample_rate()).unwrap_or(0);
    let mut bit_depth = if lossless {
        props.and_then(|p| p.bit_depth()).unwrap_or(0) as u32
    } else {
        0
    };
    let channels = props.and_then(|p| p.channels()).unwrap_or(0) as u32;
    let bitrate = props
        .and_then(|p| p.audio_bitrate().or_else(|| p.overall_bitrate()))
        .unwrap_or(0);

    let mut atmos = false;
    let mut joc_complexity: Option<u8> = None;

    if let Some(t) = &mp4_info {
        if sample_rate == 0 && t.timescale > 0 {
            sample_rate = t.timescale;
        }
        if t.entry.as_deref() == Some("alac") {
            codec = "ALAC".to_string();
            lossless = true;
            if bit_depth == 0 {
                if let Some(bd) = t.alac_bit_depth {
                    bit_depth = bd as u32;
                }
            }
        } else if t.entry.as_deref() == Some("ec-3") || t.entry.as_deref() == Some("ac-3") {
            codec = if t.entry.as_deref() == Some("ec-3") {
                "E-AC-3".to_string()
            } else {
                "AC-3".to_string()
            };
            lossless = false;
            bit_depth = 0;
            if let Some(dec3) = &t.dec3 {
                if let Some(d) = parse_dec3(dec3) {
                    if d.joc {
                        atmos = true;
                        joc_complexity = Some(d.complexity);
                    }
                }
            }
        }
    }

    let mut obj = json!({
        "v": FMT_VERSION,
        "codec": codec,
        "lossless": lossless,
        "sampleRate": sample_rate,
        "bitDepth": bit_depth,
        "channels": channels,
        "bitrate": bitrate,
        "vbr": false,
        "atmos": atmos
    });

    if let Some(c) = joc_complexity {
        if let Some(m) = obj.as_object_mut() {
            m.insert("jocComplexity".to_string(), json!(c));
        }
    }

    obj
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_dec3_joc() {
        // Minimal 5-byte dec3 with 1 sub (0), dep=0, reserved 7 bits=0, flag_ec3_extension_type_a=1, complexity=16
        // Bits: 13 (0) + 3 (0) + 19 (0) + 4 (0) + 1 (0) = 40 bits (5 bytes)
        // Next byte: 7 bits (0) + 1 bit (1) = 0x01
        // Next byte: complexity 16 = 0x10
        let buf = [0u8, 0, 0, 0, 0, 0x01, 0x10];
        let res = parse_dec3(&buf).unwrap();
        assert_eq!(
            res,
            Dec3Info {
                joc: true,
                complexity: 16
            }
        );
    }

    #[test]
    fn test_parse_dec3_no_joc() {
        let buf = [0u8, 0, 0, 0, 0, 0x00, 0x00];
        let res = parse_dec3(&buf).unwrap();
        assert!(!res.joc);
    }

    #[test]
    fn test_norm_codec() {
        assert_eq!(norm_codec(Some(FileType::Flac), ".flac", None), "FLAC");
        assert_eq!(norm_codec(Some(FileType::Mp4), ".m4a", Some("alac")), "ALAC");
        assert_eq!(norm_codec(Some(FileType::Mp4), ".m4a", Some("ec-3")), "E-AC-3");
        assert_eq!(norm_codec(Some(FileType::Mpeg), ".mp3", None), "MP3");
    }
}
