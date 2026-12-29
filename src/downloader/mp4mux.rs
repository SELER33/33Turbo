use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Pure-Rust ISO-BMFF (fMP4 / DASH `.m4s`) dual-track lossless muxer.
/// Combines a single-track fMP4 video file (`track_ID = 1`) and a single-track fMP4 audio file
/// (`track_ID` remapped to `2`) into a single standard dual-track playable `.mp4` with zero re-encoding
/// and zero external FFmpeg dependency.

#[derive(Debug, Clone)]
struct BoxSpan {
    kind: [u8; 4],
    offset: u64,
    size: u64,
}

#[derive(Debug, Clone)]
struct FragmentSpan {
    moof_offset: u64,
    moof_size: u64,
    mdat_offset: u64,
    mdat_size: u64,
    decode_time_secs: f64,
}

fn read_u32_be(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn read_u64_be(b: &[u8]) -> u64 {
    u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

fn write_u32_be(b: &mut [u8], v: u32) {
    b[0..4].copy_from_slice(&v.to_be_bytes());
}

fn write_u64_be(b: &mut [u8], v: u64) {
    b[0..8].copy_from_slice(&v.to_be_bytes());
}

fn scan_top_boxes(file: &mut File, file_len: u64) -> Result<Vec<BoxSpan>, String> {
    let mut boxes = Vec::new();
    let mut pos = 0u64;
    let mut hdr = [0u8; 16];

    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos))
            .map_err(|e| format!("读取 MP4 定位失败: {}", e))?;
        file.read_exact(&mut hdr[..8])
            .map_err(|e| format!("读取 MP4 box 头失败: {}", e))?;
        let size32 = read_u32_be(&hdr[0..4]) as u64;
        let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];

        let (size, header_len) = if size32 == 1 {
            if pos + 16 > file_len {
                return Err("MP4 64位 box 头截断".to_string());
            }
            file.read_exact(&mut hdr[8..16])
                .map_err(|e| format!("读取 MP4 64位大小失败: {}", e))?;
            let size64 = read_u64_be(&hdr[8..16]);
            (size64, 16u64)
        } else if size32 == 0 {
            (file_len - pos, 8u64)
        } else {
            (size32, 8u64)
        };

        if size < header_len || pos + size > file_len {
            return Err(format!(
                "无效 MP4 box ({:?}) size={} offset={} file_len={}",
                String::from_utf8_lossy(&kind),
                size,
                pos,
                file_len
            ));
        }

        boxes.push(BoxSpan {
            kind,
            offset: pos,
            size,
        });
        pos += size;
    }
    if pos != file_len {
        return Err(format!(
            "MP4 末尾存在 {} 字节未对齐残缺数据",
            file_len - pos
        ));
    }
    Ok(boxes)
}

fn read_box_bytes(file: &mut File, offset: u64, size: u64) -> Result<Vec<u8>, String> {
    if size > 128 * 1024 * 1024 {
        return Err("单个元数据 box 体积异常过大".to_string());
    }
    let mut buf = vec![0u8; size as usize];
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| format!("定位 box 失败: {}", e))?;
    file.read_exact(&mut buf)
        .map_err(|e| format!("读取 box 数据失败: {}", e))?;
    Ok(buf)
}

/// Parse immediate child boxes inside a container payload slice (returns `(kind, start, end)`).
fn parse_child_boxes(buf: &[u8]) -> Result<Vec<([u8; 4], usize, usize)>, String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= buf.len() {
        let size32 = read_u32_be(&buf[pos..pos + 4]) as usize;
        let kind = [buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]];
        let size = if size32 == 0 {
            buf.len() - pos
        } else if size32 == 1 {
            if pos + 16 > buf.len() {
                return Err("子 box 64位头截断".to_string());
            }
            read_u64_be(&buf[pos + 8..pos + 16]) as usize
        } else {
            size32
        };
        if size < 8 || pos + size > buf.len() {
            return Err(format!(
                "子 box 尺寸异常 ({:?})",
                String::from_utf8_lossy(&kind)
            ));
        }
        out.push((kind, pos, pos + size));
        pos += size;
    }
    Ok(out)
}

fn box_header_len(box_bytes: &[u8]) -> usize {
    if box_bytes.len() >= 16 && read_u32_be(&box_bytes[0..4]) == 1 {
        16
    } else {
        8
    }
}

fn wrap_container(kind: &[u8; 4], children: &[&[u8]]) -> Vec<u8> {
    let payload_len: usize = children.iter().map(|c| c.len()).sum();
    let total = 8 + payload_len;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(total as u32).to_be_bytes());
    out.extend_from_slice(kind);
    for c in children {
        out.extend_from_slice(c);
    }
    out
}

/// Extract track timescale from `trak -> mdia -> mdhd` (used for accurate AV interleaving).
fn extract_trak_timescale(trak: &[u8]) -> u32 {
    let hlen = box_header_len(trak);
    let Ok(children) = parse_child_boxes(&trak[hlen..]) else {
        return 1000;
    };
    for (k, s, e) in children {
        if &k == b"mdia" {
            let mdia = &trak[hlen + s..hlen + e];
            let mhlen = box_header_len(mdia);
            if let Ok(mchildren) = parse_child_boxes(&mdia[mhlen..]) {
                for (mk, ms, me) in mchildren {
                    if &mk == b"mdhd" {
                        let mdhd = &mdia[mhlen + ms..mhlen + me];
                        let dh = box_header_len(mdhd);
                        let p = &mdhd[dh..];
                        if p.len() >= 20 {
                            let ver = p[0];
                            if ver == 0 && p.len() >= 16 {
                                return read_u32_be(&p[12..16]).max(1);
                            } else if ver == 1 && p.len() >= 24 {
                                return read_u32_be(&p[20..24]).max(1);
                            }
                        }
                    }
                }
            }
        }
    }
    1000
}

/// Update `mvhd.next_track_ID` to `next_id` and `duration` to max(video, audio).
fn patch_mvhd(mvhd: &mut [u8], audio_mvhd: Option<&[u8]>, next_track_id: u32) {
    let hlen = box_header_len(mvhd);
    let p = &mut mvhd[hlen..];
    if p.len() < 100 {
        return;
    }
    let ver = p[0];
    let audio_dur_in_video_scale = audio_mvhd.and_then(|am| {
        let ah = box_header_len(am);
        let ap = &am[ah..];
        if ap.len() < 28 {
            return None;
        }
        let aver = ap[0];
        let (a_scale, a_dur) = if aver == 0 && ap.len() >= 20 {
            (read_u32_be(&ap[12..16]) as u64, read_u32_be(&ap[16..20]) as u64)
        } else if aver == 1 && ap.len() >= 32 {
            (read_u32_be(&ap[20..24]) as u64, read_u64_be(&ap[24..32]))
        } else {
            return None;
        };
        if a_scale == 0 {
            return None;
        }
        let v_scale = if ver == 0 {
            read_u32_be(&p[12..16]) as u64
        } else {
            read_u32_be(&p[20..24]) as u64
        };
        Some(a_dur.saturating_mul(v_scale) / a_scale)
    });

    if ver == 0 && p.len() >= 100 {
        if let Some(ad) = audio_dur_in_video_scale {
            let vd = read_u32_be(&p[16..20]) as u64;
            if ad > vd {
                write_u32_be(&mut p[16..20], ad.min(u32::MAX as u64) as u32);
            }
        }
        write_u32_be(&mut p[96..100], next_track_id);
    } else if ver == 1 && p.len() >= 112 {
        if let Some(ad) = audio_dur_in_video_scale {
            let vd = read_u64_be(&p[24..32]);
            if ad > vd {
                write_u64_be(&mut p[24..32], ad);
            }
        }
        write_u32_be(&mut p[108..112], next_track_id);
    }
}

/// Patch `trak -> tkhd.track_ID` in-place (preserving exact byte length).
fn patch_trak_id(trak: &mut [u8], new_track_id: u32) -> Result<(), String> {
    let hlen = box_header_len(trak);
    let children = parse_child_boxes(&trak[hlen..])?;
    for (k, s, e) in children {
        if &k == b"tkhd" {
            let tkhd = &mut trak[hlen + s..hlen + e];
            let th = box_header_len(tkhd);
            let p = &mut tkhd[th..];
            if p.len() < 24 {
                return Err("tkhd box 长度不足".to_string());
            }
            let ver = p[0];
            if ver == 0 {
                write_u32_be(&mut p[12..16], new_track_id);
            } else if ver == 1 && p.len() >= 28 {
                write_u32_be(&mut p[20..24], new_track_id);
            }
            return Ok(());
        }
    }
    Err("trak 中缺少 tkhd".to_string())
}

/// Patch `trex.track_ID` in-place (preserving exact byte length).
fn patch_trex_id(trex: &mut [u8], new_track_id: u32) -> Result<(), String> {
    let hlen = box_header_len(trex);
    let p = &mut trex[hlen..];
    if p.len() < 8 {
        return Err("trex box 长度不足".to_string());
    }
    // FullBox: 4 bytes (version + flags), then 4 bytes track_ID
    write_u32_be(&mut p[4..8], new_track_id);
    Ok(())
}

/// Extract decode time from `moof -> traf -> tfdt` (in seconds) for smooth A/V interleaving.
fn extract_moof_decode_time(moof: &[u8], timescale: u32) -> f64 {
    let hlen = box_header_len(moof);
    let Ok(children) = parse_child_boxes(&moof[hlen..]) else {
        return 0.0;
    };
    for (k, s, e) in children {
        if &k == b"traf" {
            let traf = &moof[hlen + s..hlen + e];
            let th = box_header_len(traf);
            if let Ok(tchildren) = parse_child_boxes(&traf[th..]) {
                for (tk, ts, te) in tchildren {
                    if &tk == b"tfdt" {
                        let tfdt = &traf[th + ts..th + te];
                        let fh = box_header_len(tfdt);
                        let p = &tfdt[fh..];
                        if p.len() >= 8 {
                            let ver = p[0];
                            let raw = if ver == 1 && p.len() >= 12 {
                                read_u64_be(&p[4..12])
                            } else {
                                read_u32_be(&p[4..8]) as u64
                            };
                            return raw as f64 / timescale.max(1) as f64;
                        }
                    }
                }
            }
        }
    }
    0.0
}

/// Patch `moof -> mfhd.sequence_number` and (optionally) `moof -> traf -> tfhd.track_ID` in-place.
/// Because byte length is unchanged, `trun.data_offset` remains 100% valid!
fn patch_moof_in_place(
    moof: &mut [u8],
    new_seq_num: u32,
    new_track_id: Option<u32>,
) -> Result<(), String> {
    let hlen = box_header_len(moof);
    let children = parse_child_boxes(&moof[hlen..])?;
    for (k, s, e) in children {
        if &k == b"mfhd" {
            let mfhd = &mut moof[hlen + s..hlen + e];
            let mh = box_header_len(mfhd);
            if mfhd.len() >= mh + 8 {
                write_u32_be(&mut mfhd[mh + 4..mh + 8], new_seq_num);
            }
        } else if &k == b"traf" {
            if let Some(tid) = new_track_id {
                let traf = &mut moof[hlen + s..hlen + e];
                let th = box_header_len(traf);
                let tchildren = parse_child_boxes(&traf[th..])?;
                for (tk, ts, te) in tchildren {
                    if &tk == b"tfhd" {
                        let tfhd = &mut traf[th + ts..th + te];
                        let fh = box_header_len(tfhd);
                        if tfhd.len() >= fh + 8 {
                            write_u32_be(&mut tfhd[fh + 4..fh + 8], tid);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

struct ParsedFmp4 {
    ftyp: Vec<u8>,
    mvhd: Vec<u8>,
    trak: Vec<u8>,
    trex: Vec<u8>,
    fragments: Vec<FragmentSpan>,
}

fn inspect_fmp4(file: &mut File) -> Result<ParsedFmp4, String> {
    let file_len = file
        .metadata()
        .map_err(|e| format!("读取文件大小失败: {}", e))?
        .len();
    let top = scan_top_boxes(file, file_len)?;

    let ftyp_span = top
        .iter()
        .find(|b| &b.kind == b"ftyp")
        .ok_or_else(|| "输入流缺少 ftyp 头（不是标准 fMP4/m4s）".to_string())?;
    let ftyp = read_box_bytes(file, ftyp_span.offset, ftyp_span.size)?;

    let moov_count = top.iter().filter(|b| &b.kind == b"moov").count();
    if moov_count > 1 {
        return Err("输入流包含多个 moov 初始化段，无法安全无损合流".to_string());
    }
    let moov_span = top
        .iter()
        .find(|b| &b.kind == b"moov")
        .ok_or_else(|| "输入流缺少 moov 元数据".to_string())?;
    let moov = read_box_bytes(file, moov_span.offset, moov_span.size)?;
    let moov_hlen = box_header_len(&moov);
    let moov_children = parse_child_boxes(&moov[moov_hlen..])?;

    let mut mvhd: Option<Vec<u8>> = None;
    let mut trak: Option<Vec<u8>> = None;
    let mut trex: Option<Vec<u8>> = None;

    for (k, s, e) in moov_children {
        let slice = &moov[moov_hlen + s..moov_hlen + e];
        if &k == b"mvhd" && mvhd.is_none() {
            mvhd = Some(slice.to_vec());
        } else if &k == b"trak" && trak.is_none() {
            trak = Some(slice.to_vec());
        } else if &k == b"mvex" {
            let mh = box_header_len(slice);
            if let Ok(mxc) = parse_child_boxes(&slice[mh..]) {
                for (mk, ms, me) in mxc {
                    if &mk == b"trex" && trex.is_none() {
                        trex = Some(slice[mh + ms..mh + me].to_vec());
                    }
                }
            }
        }
    }

    let mvhd = mvhd.ok_or_else(|| "moov 中缺少 mvhd".to_string())?;
    let trak = trak.ok_or_else(|| "moov 中缺少 trak".to_string())?;
    let timescale = extract_trak_timescale(&trak);

    // Synthesize a standard default trex if missing
    let trex = trex.unwrap_or_else(|| {
        let mut t = vec![0u8; 32];
        write_u32_be(&mut t[0..4], 32);
        t[4..8].copy_from_slice(b"trex");
        // version/flags = 0, track_id = 1, default_sample_description_index = 1
        write_u32_be(&mut t[12..16], 1);
        write_u32_be(&mut t[16..20], 1);
        t
    });

    // Pair consecutive moof + mdat boxes
    let mut fragments = Vec::new();
    let mut i = 0;
    while i < top.len() {
        if &top[i].kind == b"moof" {
            if i + 1 < top.len() && &top[i + 1].kind == b"mdat" {
                let moof_bytes = read_box_bytes(file, top[i].offset, top[i].size)?;
                let dt = extract_moof_decode_time(&moof_bytes, timescale);
                fragments.push(FragmentSpan {
                    moof_offset: top[i].offset,
                    moof_size: top[i].size,
                    mdat_offset: top[i + 1].offset,
                    mdat_size: top[i + 1].size,
                    decode_time_secs: dt,
                });
                i += 2;
                continue;
            }
        }
        i += 1;
    }

    if fragments.is_empty() {
        return Err("输入流不是分段 fMP4 格式（未找到 moof/mdat 片段）".to_string());
    }

    Ok(ParsedFmp4 {
        ftyp,
        mvhd,
        trak,
        trex,
        fragments,
    })
}

/// Validate a standalone fMP4 initialization segment (`#EXT-X-MAP`).
/// Rejects empty payloads, truncated/unaligned boxes, multiple `moov` boxes, or malformed `moov` children.
pub(super) fn validate_fmp4_init_bytes(bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("初始化段为空".to_string());
    }
    let mut pos = 0usize;
    let mut moov_slice: Option<&[u8]> = None;
    let mut moov_count = 0usize;

    while pos + 8 <= bytes.len() {
        let size32 = read_u32_be(&bytes[pos..pos + 4]) as u64;
        let kind = [
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ];
        let (size, header_len) = if size32 == 1 {
            if pos + 16 > bytes.len() {
                return Err("MP4 64位 box 头截断".to_string());
            }
            (read_u64_be(&bytes[pos + 8..pos + 16]), 16u64)
        } else if size32 == 0 {
            ((bytes.len() - pos) as u64, 8u64)
        } else {
            (size32, 8u64)
        };
        if size < header_len || pos as u64 + size > bytes.len() as u64 {
            return Err(format!(
                "无效 MP4 box ({}) size={} offset={} len={}",
                String::from_utf8_lossy(&kind),
                size,
                pos,
                bytes.len()
            ));
        }
        let end = pos + size as usize;
        if &kind == b"moov" {
            moov_count += 1;
            moov_slice = Some(&bytes[pos..end]);
        }
        pos = end;
    }
    if pos != bytes.len() {
        return Err(format!(
            "初始化段末尾存在 {} 字节未对齐残缺数据",
            bytes.len() - pos
        ));
    }
    if moov_count == 0 {
        return Err("初始化段缺少 moov 元数据".to_string());
    }
    if moov_count > 1 {
        return Err("初始化段包含多个 moov，无法安全合并".to_string());
    }
    let moov = moov_slice.ok_or_else(|| "初始化段缺少 moov 元数据".to_string())?;
    let hlen = box_header_len(moov);
    let children = parse_child_boxes(&moov[hlen..])?;
    let has_mvhd = children.iter().any(|(k, _, _)| k == b"mvhd");
    let has_trak = children.iter().any(|(k, _, _)| k == b"trak");
    if !has_mvhd || !has_trak {
        return Err("初始化段 moov 缺少必要的 mvhd 或 trak 结构".to_string());
    }
    Ok(())
}

/// Extract `(track_ID, Option<base_media_decode_time>)` for each `traf` inside a `moof`.
fn extract_moof_track_dts(moof: &[u8]) -> Result<Vec<(u32, Option<u64>)>, String> {
    let hlen = box_header_len(moof);
    let children = parse_child_boxes(&moof[hlen..])?;
    let mut out = Vec::new();
    for (k, s, e) in children {
        if &k != b"traf" {
            continue;
        }
        let traf = &moof[hlen + s..hlen + e];
        let th = box_header_len(traf);
        let tchildren = parse_child_boxes(&traf[th..])?;
        let mut track_id: Option<u32> = None;
        let mut dt: Option<u64> = None;
        for (tk, ts, te) in tchildren {
            let sub = &traf[th + ts..th + te];
            let sh = box_header_len(sub);
            let p = &sub[sh..];
            if &tk == b"tfhd" && p.len() >= 8 {
                track_id = Some(read_u32_be(&p[4..8]));
            } else if &tk == b"tfdt" && p.len() >= 8 {
                let ver = p[0];
                dt = if ver == 1 && p.len() >= 12 {
                    Some(read_u64_be(&p[4..12]))
                } else {
                    Some(read_u32_be(&p[4..8]) as u64)
                };
            }
        }
        if let Some(tid) = track_id {
            out.push((tid, dt));
        }
    }
    Ok(out)
}

/// Validate an assembled fMP4 file before finalizing it to the user's download folder.
/// Ensures aligned top-level boxes, exactly one `moov` placed before all `moof` fragments,
/// valid `mvhd`/`trak` inside `moov`, paired `moof`+`mdat` fragments, and no `tfdt` timeline reset to 0.
pub(super) fn validate_assembled_fmp4(path: &Path) -> Result<(), String> {
    let mut file = File::open(path).map_err(|e| format!("无法打开待校验的视频文件: {}", e))?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("读取文件大小失败: {}", e))?
        .len();
    if file_len == 0 {
        return Err("合并后的视频文件为空".to_string());
    }
    let top = scan_top_boxes(&mut file, file_len)?;

    let mut moov_idx: Option<usize> = None;
    let mut moov_count = 0usize;
    let mut first_moof_idx: Option<usize> = None;
    for (idx, b) in top.iter().enumerate() {
        if &b.kind == b"moov" {
            moov_count += 1;
            if moov_idx.is_none() {
                moov_idx = Some(idx);
            }
        } else if &b.kind == b"moof" && first_moof_idx.is_none() {
            first_moof_idx = Some(idx);
        }
    }
    if moov_count == 0 {
        return Err("合并后的视频缺少初始化元数据（moov）".to_string());
    }
    if moov_count > 1 {
        return Err("合并后的视频包含多个初始化段（moov），无法保证完整播放".to_string());
    }
    let moov_i = moov_idx.unwrap();
    if let Some(moof_i) = first_moof_idx {
        if moov_i > moof_i {
            return Err("合并后的视频初始化段（moov）位置异常，无法保证完整播放".to_string());
        }
    }
    let moov_bytes = read_box_bytes(&mut file, top[moov_i].offset, top[moov_i].size)?;
    let moov_hlen = box_header_len(&moov_bytes);
    let moov_children = parse_child_boxes(&moov_bytes[moov_hlen..])?;
    if !moov_children.iter().any(|(k, _, _)| k == b"mvhd")
        || !moov_children.iter().any(|(k, _, _)| k == b"trak")
    {
        return Err("合并后的视频 moov 缺少必要的 mvhd 或 trak 结构".to_string());
    }

    let mut moof_pairs = 0usize;
    let mut last_dt_by_track: HashMap<u32, u64> = HashMap::new();
    let mut i = 0usize;
    while i < top.len() {
        if &top[i].kind == b"moof" {
            if i + 1 >= top.len() || &top[i + 1].kind != b"mdat" {
                return Err("合并后的视频存在未配对的 moof 片段，无法保证完整播放".to_string());
            }
            let moof_bytes = read_box_bytes(&mut file, top[i].offset, top[i].size)?;
            for (tid, dt_opt) in extract_moof_track_dts(&moof_bytes)? {
                if let Some(cur_dt) = dt_opt {
                    if let Some(&prev_dt) = last_dt_by_track.get(&tid) {
                        if prev_dt > 0 && cur_dt == 0 {
                            return Err(
                                "合并后的视频时间轴发生重置，无法保证完整播放，请换一个视频来源。"
                                    .to_string(),
                            );
                        }
                    }
                    last_dt_by_track.insert(tid, cur_dt);
                }
            }
            moof_pairs += 1;
            i += 2;
            continue;
        }
        i += 1;
    }

    if moof_pairs == 0 {
        return Err("合并后的视频未包含任何有效媒体片段（moof/mdat）".to_string());
    }
    Ok(())
}

fn copy_file_range<W: Write>(
    src: &mut File,
    offset: u64,
    mut remaining: u64,
    dst: &mut W,
    buf: &mut [u8],
) -> Result<(), String> {
    src.seek(SeekFrom::Start(offset))
        .map_err(|e| format!("定位源媒体流失败: {}", e))?;
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = src
            .read(&mut buf[..want])
            .map_err(|e| format!("读取源媒体流失败: {}", e))?;
        if n == 0 {
            return Err("源媒体流意外提前结束".to_string());
        }
        dst.write_all(&buf[..n])
            .map_err(|e| format!("写入合并 MP4 失败: {}", e))?;
        remaining -= n as u64;
    }
    Ok(())
}

/// Losslessly mux `video_path` (fMP4/m4s) + `audio_path` (fMP4/m4s) into a single playable `.mp4`.
pub fn mux_fmp4_av(video_path: &Path, audio_path: &Path, output_path: &Path) -> Result<(), String> {
    let mut vfile =
        File::open(video_path).map_err(|e| format!("无法打开视频流文件: {}", e))?;
    let mut afile =
        File::open(audio_path).map_err(|e| format!("无法打开音频流文件: {}", e))?;

    let mut v = inspect_fmp4(&mut vfile)?;
    let mut a = inspect_fmp4(&mut afile)?;

    // Ensure video track is ID 1 and audio track is ID 2
    patch_trak_id(&mut v.trak, 1)?;
    patch_trex_id(&mut v.trex, 1)?;
    patch_trak_id(&mut a.trak, 2)?;
    patch_trex_id(&mut a.trex, 2)?;
    patch_mvhd(&mut v.mvhd, Some(&a.mvhd), 3);

    let mvex = wrap_container(b"mvex", &[&v.trex, &a.trex]);
    let moov = wrap_container(b"moov", &[&v.mvhd, &v.trak, &a.trak, &mvex]);

    let out_file =
        File::create(output_path).map_err(|e| format!("创建合并 MP4 失败: {}", e))?;
    let mut writer = BufWriter::with_capacity(256 * 1024, out_file);
    let mut copy_buf = vec![0u8; 256 * 1024];

    writer
        .write_all(&v.ftyp)
        .map_err(|e| format!("写入 ftyp 失败: {}", e))?;
    writer
        .write_all(&moov)
        .map_err(|e| format!("写入 moov 失败: {}", e))?;

    // Interleave video & audio fragments strictly by decode timestamp for instant playback & seeking!
    let mut vi = 0usize;
    let mut ai = 0usize;
    let mut seq_num: u32 = 1;

    while vi < v.fragments.len() || ai < a.fragments.len() {
        let take_video = match (v.fragments.get(vi), a.fragments.get(ai)) {
            (Some(vf), Some(af)) => vf.decode_time_secs <= af.decode_time_secs,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };

        if take_video {
            let frag = &v.fragments[vi];
            let mut moof = read_box_bytes(&mut vfile, frag.moof_offset, frag.moof_size)?;
            patch_moof_in_place(&mut moof, seq_num, Some(1))?;
            writer
                .write_all(&moof)
                .map_err(|e| format!("写入视频 moof 失败: {}", e))?;
            copy_file_range(
                &mut vfile,
                frag.mdat_offset,
                frag.mdat_size,
                &mut writer,
                &mut copy_buf,
            )?;
            vi += 1;
        } else {
            let frag = &a.fragments[ai];
            let mut moof = read_box_bytes(&mut afile, frag.moof_offset, frag.moof_size)?;
            patch_moof_in_place(&mut moof, seq_num, Some(2))?;
            writer
                .write_all(&moof)
                .map_err(|e| format!("写入音频 moof 失败: {}", e))?;
            copy_file_range(
                &mut afile,
                frag.mdat_offset,
                frag.mdat_size,
                &mut writer,
                &mut copy_buf,
            )?;
            ai += 1;
        }
        seq_num = seq_num.wrapping_add(1);
    }

    writer
        .flush()
        .map_err(|e| format!("刷新合并 MP4 文件失败: {}", e))?;
    Ok(())
}

fn build_ffmpeg_mp4_mux_args(
    video_path: &Path,
    audio_path: &Path,
    output_path: &Path,
) -> Vec<OsString> {
    vec![
        OsString::from("-y"),
        OsString::from("-loglevel"),
        OsString::from("error"),
        OsString::from("-i"),
        video_path.as_os_str().to_os_string(),
        OsString::from("-i"),
        audio_path.as_os_str().to_os_string(),
        OsString::from("-c"),
        OsString::from("copy"),
        OsString::from("-movflags"),
        OsString::from("+faststart"),
        OsString::from("-f"),
        OsString::from("mp4"),
        output_path.as_os_str().to_os_string(),
    ]
}

fn mux_av_to_mp4_with_bin(
    ffmpeg_bin: Option<&Path>,
    video_path: &Path,
    audio_path: &Path,
    output_path: &Path,
) -> Result<&'static str, String> {
    if let Some(ffmpeg_bin) = ffmpeg_bin {
        let mut cmd = std::process::Command::new(ffmpeg_bin);
        cmd.args(build_ffmpeg_mp4_mux_args(video_path, audio_path, output_path));

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        if let Ok(status) = cmd.status() {
            let non_empty = std::fs::metadata(output_path)
                .map(|m| m.is_file() && m.len() > 0)
                .unwrap_or(false);
            if status.success() && non_empty {
                return Ok("ffmpeg");
            }
        }
        let _ = std::fs::remove_file(output_path);
    }

    // Zero-dependency pure Rust fMP4 dual-track muxer!
    mux_fmp4_av(video_path, audio_path, output_path)?;
    Ok("rust-fmp4")
}

/// Optional accelerator: if user already has `ffmpeg.exe` in PATH or beside `turbo-dl.exe`,
/// use `-c copy -movflags +faststart -f mp4` (zero console window); otherwise fall back cleanly to pure-Rust `mux_fmp4_av`.
pub fn mux_av_to_mp4(video_path: &Path, audio_path: &Path, output_path: &Path) -> Result<&'static str, String> {
    mux_av_to_mp4_with_bin(find_local_ffmpeg().as_deref(), video_path, audio_path, output_path)
}

fn find_local_ffmpeg() -> Option<std::path::PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let beside = dir.join(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" });
            if beside.is_file() {
                return Some(beside);
            }
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        let sep = if cfg!(windows) { ';' } else { ':' };
        let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        for dir in path_var.split(sep) {
            let candidate = Path::new(dir).join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn make_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let len = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn make_synthetic_fmp4(timescale: u32, decode_times: &[u32], marker: u8) -> Vec<u8> {
        let ftyp = make_box(b"ftyp", b"iso5\x00\x00\x00\x01iso5dash");

        let mut mvhd_payload = vec![0u8; 100];
        write_u32_be(&mut mvhd_payload[12..16], 1000); // timescale
        write_u32_be(&mut mvhd_payload[16..20], 10000); // duration
        write_u32_be(&mut mvhd_payload[96..100], 2); // next_track_id
        let mvhd = make_box(b"mvhd", &mvhd_payload);

        let mut tkhd_payload = vec![0u8; 84];
        write_u32_be(&mut tkhd_payload[12..16], 1); // track_id = 1
        let tkhd = make_box(b"tkhd", &tkhd_payload);

        let mut mdhd_payload = vec![0u8; 24];
        write_u32_be(&mut mdhd_payload[12..16], timescale);
        let mdhd = make_box(b"mdhd", &mdhd_payload);
        let mdia = wrap_container(b"mdia", &[&mdhd]);
        let trak = wrap_container(b"trak", &[&tkhd, &mdia]);

        let mut trex_payload = vec![0u8; 24];
        write_u32_be(&mut trex_payload[4..8], 1);
        write_u32_be(&mut trex_payload[8..12], 1);
        let trex = make_box(b"trex", &trex_payload);
        let mvex = wrap_container(b"mvex", &[&trex]);
        let moov = wrap_container(b"moov", &[&mvhd, &trak, &mvex]);

        let mut out = Vec::new();
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&moov);

        for (i, &dt) in decode_times.iter().enumerate() {
            let mut mfhd_p = vec![0u8; 8];
            write_u32_be(&mut mfhd_p[4..8], (i + 1) as u32);
            let mfhd = make_box(b"mfhd", &mfhd_p);

            let mut tfhd_p = vec![0u8; 8];
            write_u32_be(&mut tfhd_p[4..8], 1);
            let tfhd = make_box(b"tfhd", &tfhd_p);

            let mut tfdt_p = vec![0u8; 8];
            write_u32_be(&mut tfdt_p[4..8], dt);
            let tfdt = make_box(b"tfdt", &tfdt_p);

            let traf = wrap_container(b"traf", &[&tfhd, &tfdt]);
            let moof = wrap_container(b"moof", &[&mfhd, &traf]);
            let mdat = make_box(b"mdat", &[marker; 64]);

            out.extend_from_slice(&moof);
            out.extend_from_slice(&mdat);
        }
        out
    }

    #[test]
    fn test_pure_rust_fmp4_dual_track_muxer() {
        let tmp = std::env::temp_dir().join(format!("turbo_dl_mux_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let vp = tmp.join("video.m4s");
        let ap = tmp.join("audio.m4s");
        let outp = tmp.join("merged.mp4");

        // Video: 0s, 2s (timescale 1000); Audio: 1s, 3s (timescale 48000)
        fs::write(&vp, make_synthetic_fmp4(1000, &[0, 2000], 0xAA)).unwrap();
        fs::write(&ap, make_synthetic_fmp4(48000, &[48000, 144000], 0xBB)).unwrap();

        mux_fmp4_av(&vp, &ap, &outp).expect("pure-Rust fMP4 mux should succeed");

        let mut f = File::open(&outp).unwrap();
        let len = f.metadata().unwrap().len();
        let top = scan_top_boxes(&mut f, len).unwrap();
        assert_eq!(&top[0].kind, b"ftyp");
        assert_eq!(&top[1].kind, b"moov");

        // Verify moov contains 2 tracks (ID=1 video, ID=2 audio) and mvex contains 2 trex
        let moov = read_box_bytes(&mut f, top[1].offset, top[1].size).unwrap();
        let mc = parse_child_boxes(&moov[8..]).unwrap();
        let traks: Vec<_> = mc.iter().filter(|(k, _, _)| k == b"trak").collect();
        assert_eq!(traks.len(), 2, "merged mp4 must have 2 tracks (video + audio)");

        // Verify 4 interleaved moof+mdat pairs in order: V(0s), A(1s), V(2s), A(3s) with seq 1..4
        let moofs: Vec<_> = top.iter().filter(|b| &b.kind == b"moof").collect();
        let mdats: Vec<_> = top.iter().filter(|b| &b.kind == b"mdat").collect();
        assert_eq!(moofs.len(), 4);
        assert_eq!(mdats.len(), 4);

        let expected_track_ids = [1u32, 2, 1, 2];
        let expected_markers = [0xAAu8, 0xBB, 0xAA, 0xBB];
        for i in 0..4 {
            let mb = read_box_bytes(&mut f, moofs[i].offset, moofs[i].size).unwrap();
            let children = parse_child_boxes(&mb[8..]).unwrap();
            let mfhd = children.iter().find(|(k, _, _)| k == b"mfhd").unwrap();
            let seq = read_u32_be(&mb[8 + mfhd.1 + 12..8 + mfhd.1 + 16]);
            assert_eq!(seq, (i + 1) as u32);

            let traf = children.iter().find(|(k, _, _)| k == b"traf").unwrap();
            let tchildren = parse_child_boxes(&mb[8 + traf.1 + 8..8 + traf.2]).unwrap();
            let tfhd = tchildren.iter().find(|(k, _, _)| k == b"tfhd").unwrap();
            let tid = read_u32_be(&mb[8 + traf.1 + 8 + tfhd.1 + 12..8 + traf.1 + 8 + tfhd.1 + 16]);
            assert_eq!(tid, expected_track_ids[i]);

            let db = read_box_bytes(&mut f, mdats[i].offset, mdats[i].size).unwrap();
            assert_eq!(db[8], expected_markers[i]);
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_ffmpeg_mux_args_specify_mp4_for_tmp_output() {
        let vp = Path::new("video.m4s");
        let ap = Path::new("audio.m4s");
        let out = Path::new("output.550e8400-e29b-41d4-a716-446655440000.tmp");
        let args: Vec<String> = build_ffmpeg_mp4_mux_args(vp, ap, out)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        let f_pos = args.iter().position(|a| a == "-f").expect("missing -f flag");
        assert_eq!(args.get(f_pos + 1).map(String::as_str), Some("mp4"));
        assert_eq!(args.last().map(String::as_str), Some("output.550e8400-e29b-41d4-a716-446655440000.tmp"));
        assert!(f_pos + 1 < args.len() - 1, "-f mp4 must appear before output path");
        assert!(args.windows(2).any(|w| w == ["-c", "copy"]));
        assert!(args.windows(2).any(|w| w == ["-movflags", "+faststart"]));
    }

    #[cfg(windows)]
    #[test]
    fn test_mux_av_to_mp4_with_fake_ffmpeg_tmp_and_fallback() {
        let tmp = std::env::temp_dir().join(format!("turbo_dl_ffmux_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let vp = tmp.join("video.m4s");
        let ap = tmp.join("audio.m4s");
        let out_tmp = tmp.join(format!("output.{}.tmp", uuid::Uuid::new_v4()));
        fs::write(&vp, make_synthetic_fmp4(1000, &[0, 2000], 0xAA)).unwrap();
        fs::write(&ap, make_synthetic_fmp4(48000, &[0, 96000], 0xBB)).unwrap();

        // Fake FFmpeg that strictly requires `-f mp4` before writing output.
        let good_cmd = tmp.join("fake_ffmpeg_ok.cmd");
        fs::write(
            &good_cmd,
            "@echo off\r\nsetlocal enabledelayedexpansion\r\nset \"FOUND=\"\r\nset \"LAST=\"\r\nset \"PREV=\"\r\n:loop\r\nif \"%~1\"==\"\" goto done\r\nif \"!PREV!\"==\"-f\" if \"%~1\"==\"mp4\" set \"FOUND=1\"\r\nset \"PREV=%~1\"\r\nset \"LAST=%~1\"\r\nshift\r\ngoto loop\r\n:done\r\nif not defined FOUND exit /b 1\r\necho FFMPEG_MP4_OK>\"!LAST!\"\r\nexit /b 0\r\n",
        )
        .unwrap();

        let eng = mux_av_to_mp4_with_bin(Some(&good_cmd), &vp, &ap, &out_tmp)
            .expect("fake ffmpeg should accept -f mp4 with .tmp output");
        assert_eq!(eng, "ffmpeg");
        assert!(fs::read_to_string(&out_tmp).unwrap().contains("FFMPEG_MP4_OK"));

        // Fake FFmpeg that creates a 0-byte .tmp and fails -> must fall back cleanly to rust-fmp4.
        let bad_cmd = tmp.join("fake_ffmpeg_empty.cmd");
        fs::write(
            &bad_cmd,
            "@echo off\r\nsetlocal enabledelayedexpansion\r\nset \"LAST=\"\r\n:loop\r\nif \"%~1\"==\"\" goto done\r\nset \"LAST=%~1\"\r\nshift\r\ngoto loop\r\n:done\r\ntype nul >\"!LAST!\"\r\nexit /b 1\r\n",
        )
        .unwrap();
        let _ = fs::remove_file(&out_tmp);
        let eng2 = mux_av_to_mp4_with_bin(Some(&bad_cmd), &vp, &ap, &out_tmp)
            .expect("should fall back to pure-Rust muxer");
        assert_eq!(eng2, "rust-fmp4");
        validate_assembled_fmp4(&out_tmp).expect("fallback output must be valid fMP4");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_validate_assembled_fmp4_rejects_dual_moov_and_tfdt_reset() {
        let tmp = std::env::temp_dir().join(format!("turbo_dl_val_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();

        let valid = make_synthetic_fmp4(1000, &[0, 2000], 0x11);
        let valid_p = tmp.join("valid.mp4");
        fs::write(&valid_p, &valid).unwrap();
        validate_assembled_fmp4(&valid_p).expect("valid single-moov fMP4 should pass");

        // Dual moov (concatenating two complete init+segment streams) must be rejected.
        let mut dual = valid.clone();
        dual.extend_from_slice(&make_synthetic_fmp4(1000, &[2000], 0x22));
        let dual_p = tmp.join("dual.mp4");
        fs::write(&dual_p, &dual).unwrap();
        let err = validate_assembled_fmp4(&dual_p).unwrap_err();
        assert!(err.contains("多个初始化段"), "unexpected err: {err}");

        // tfdt reset to 0 after > 0 must be rejected.
        let reset = make_synthetic_fmp4(1000, &[0, 2000, 0], 0x33);
        let reset_p = tmp.join("reset.mp4");
        fs::write(&reset_p, &reset).unwrap();
        let err2 = validate_assembled_fmp4(&reset_p).unwrap_err();
        assert!(err2.contains("时间轴"), "unexpected err: {err2}");

        // Init-only validation
        let mut init_only = make_synthetic_fmp4(1000, &[0], 0x44);
        // Strip moof+mdat at end
        let mut cur = 0usize;
        while cur + 8 <= init_only.len() {
            let sz = read_u32_be(&init_only[cur..cur + 4]) as usize;
            if &init_only[cur + 4..cur + 8] == b"moof" {
                init_only.truncate(cur);
                break;
            }
            cur += sz;
        }
        validate_fmp4_init_bytes(&init_only).expect("valid init bytes should pass");
        assert!(validate_fmp4_init_bytes(&dual).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }
}
