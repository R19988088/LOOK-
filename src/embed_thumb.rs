//! 直接从文件里取内置缩略图，避免为了缩略图把整张几千万像素的原图解一遍。
//!
//! 支持：
//! - Photoshop 系（PSD / Photoshop 存的 TIFF）：图像资源块 1036（0x040C）里的 JPEG 缩略图；
//! - 普通 TIFF：IFD1 里的 JPEG 缩略图（tag 513/514）；
//! - JPEG：EXIF APP1 里的 IFD1 缩略图。
//!
//! SAI/SAI2/SSSP 的内置预览块走 `paint::thumbnail`，不在这里重复。

use image::DynamicImage;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// 尝试读取图片文件自带的缩略图；没有或格式不认识返回 None（调用方退回整页解码）。
pub fn embedded_thumbnail(path: &Path) -> Option<DynamicImage> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let img = match ext.as_str() {
        "tif" | "tiff" => tiff_thumbnail(path)?,
        "psd" => psd_thumbnail(path)?,
        "jpg" | "jpeg" | "jfif" => jpeg_exif_thumbnail(path)?,
        _ => return None,
    };
    if img.width() == 0 || img.height() == 0 || img.width() > 1024 || img.height() > 1024 {
        return None;
    }
    Some(img)
}

/// 解析 Photoshop Image Resources 块（8BIM），取 1036 / 1033 号缩略图资源里的 JPEG。
fn photoshop_resource_thumb(res: &[u8]) -> Option<DynamicImage> {
    let mut pos = 0usize;
    while pos + 12 <= res.len() {
        if &res[pos..pos + 4] != b"8BIM" {
            pos += 1;
            continue;
        }
        let id = u16::from_be_bytes([res[pos + 4], res[pos + 5]]);
        let name_len = res[pos + 6] as usize;
        let mut p = pos + 7 + name_len;
        if (1 + name_len) % 2 != 0 {
            p += 1;
        }
        if p + 4 > res.len() {
            break;
        }
        let size = u32::from_be_bytes([res[p], res[p + 1], res[p + 2], res[p + 3]]) as usize;
        let start = p + 4;
        let Some(end) = start.checked_add(size).filter(|&e| e <= res.len()) else {
            break;
        };
        if (id == 0x040c || id == 0x0409) && size > 30 {
            let blob = &res[start..end];
            // 28 字节头（格式/宽/高/行宽/总大小/压缩大小/bpp/plane），后面紧跟 JPEG
            if blob.len() > 30 && blob[28] == 0xFF && blob[29] == 0xD8 {
                if let Ok(img) = image::load_from_memory(&blob[28..]) {
                    return Some(img);
                }
            }
        }
        pos = end + (size & 1);
    }
    None
}

/// PSD：26 字节文件头 -> 颜色模式数据 -> 图像资源块。
fn psd_thumbnail(path: &Path) -> Option<DynamicImage> {
    let mut f = File::open(path).ok()?;
    let mut hdr = [0u8; 26];
    f.read_exact(&mut hdr).ok()?;
    if &hdr[0..4] != b"8BPS" {
        return None;
    }
    let cm_len = read_u32_be(&mut f)? as u64;
    f.seek(SeekFrom::Current(cm_len as i64)).ok()?;
    let ir_len = read_u32_be(&mut f)? as usize;
    if ir_len == 0 || ir_len > 32 * 1024 * 1024 {
        return None;
    }
    let mut res = vec![0u8; ir_len];
    f.read_exact(&mut res).ok()?;
    photoshop_resource_thumb(&res)
}

fn read_u16_at(b: &[u8], le: bool) -> u16 {
    if le {
        u16::from_le_bytes([b[0], b[1]])
    } else {
        u16::from_be_bytes([b[0], b[1]])
    }
}

fn read_u32_at(b: &[u8], le: bool) -> u32 {
    if le {
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    } else {
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    }
}

fn read_u32_be(f: &mut File) -> Option<u32> {
    let mut b = [0u8; 4];
    f.read_exact(&mut b).ok()?;
    Some(u32::from_be_bytes(b))
}

/// TIFF：IFD0 的 Photoshop 资源 tag 34377 优先；没有就看 IFD1 的 JPEG 缩略图 tag 513/514。
fn tiff_thumbnail(path: &Path) -> Option<DynamicImage> {
    let mut f = File::open(path).ok()?;
    let mut hdr = [0u8; 8];
    f.read_exact(&mut hdr).ok()?;
    let le = match &hdr[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    if read_u16_at(&hdr[2..4], le) != 42 {
        return None;
    }
    let mut ifd_off = read_u32_at(&hdr[4..8], le);
    let mut depth = 0usize;
    while ifd_off != 0 && depth < 2 {
        depth += 1;
        f.seek(SeekFrom::Start(ifd_off as u64)).ok()?;
        let mut nb = [0u8; 2];
        f.read_exact(&mut nb).ok()?;
        let n = read_u16_at(&nb, le) as usize;
        if n == 0 || n > 4096 {
            return None;
        }
        let mut entries = vec![0u8; n * 12];
        f.read_exact(&mut entries).ok()?;
        let mut nxt = [0u8; 4];
        f.read_exact(&mut nxt).ok()?;
        let next_ifd = read_u32_at(&nxt, le);
        let mut jpeg_off = 0u32;
        let mut jpeg_len = 0u32;
        for e in entries.chunks_exact(12) {
            let tag = read_u16_at(&e[0..2], le);
            let typ = read_u16_at(&e[2..4], le);
            let cnt = read_u32_at(&e[4..8], le);
            if tag == 34377 && (typ == 1 || typ == 6 || typ == 7) {
                let size = cnt as usize;
                if size < 16 || size > 16 * 1024 * 1024 {
                    continue;
                }
                let off = read_u32_at(&e[8..12], le);
                f.seek(SeekFrom::Start(off as u64)).ok()?;
                let mut res = vec![0u8; size];
                if f.read_exact(&mut res).is_ok() {
                    if let Some(img) = photoshop_resource_thumb(&res) {
                        return Some(img);
                    }
                }
            }
            if depth == 2 && (tag == 513 || tag == 514) && typ == 4 && cnt == 1 {
                let v = read_u32_at(&e[8..12], le);
                if tag == 513 {
                    jpeg_off = v;
                } else {
                    jpeg_len = v;
                }
            }
        }
        if depth == 2 && jpeg_off != 0 && jpeg_len > 32 && jpeg_len <= 4 * 1024 * 1024 {
            f.seek(SeekFrom::Start(jpeg_off as u64)).ok()?;
            let mut b = vec![0u8; jpeg_len as usize];
            if f.read_exact(&mut b).is_ok() && b[0] == 0xFF && b[1] == 0xD8 {
                if let Ok(img) = image::load_from_memory(&b) {
                    return Some(img);
                }
            }
        }
        ifd_off = next_ifd;
    }
    None
}

/// JPEG 的 EXIF APP1 里常带一张 160px 左右的小图（IFD1 的 0x0201/0x0202）。
fn jpeg_exif_thumbnail(path: &Path) -> Option<DynamicImage> {
    let mut f = File::open(path).ok()?;
    let mut soi = [0u8; 2];
    f.read_exact(&mut soi).ok()?;
    if soi != [0xFF, 0xD8] {
        return None;
    }
    let mut scanned = 0u64;
    while scanned < 1024 * 1024 {
        let mut m = [0u8; 2];
        if f.read_exact(&mut m).is_err() {
            break;
        }
        scanned += 2;
        if m[0] != 0xFF {
            continue;
        }
        let mut marker = m[1];
        while marker == 0xFF {
            let mut one = [0u8; 1];
            f.read_exact(&mut one).ok()?;
            scanned += 1;
            marker = one[0];
        }
        if marker == 0xD9 || marker == 0xDA || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            break;
        }
        let mut lb = [0u8; 2];
        f.read_exact(&mut lb).ok()?;
        scanned += 2;
        let len = u16::from_be_bytes(lb) as usize;
        if len < 2 {
            break;
        }
        let payload = len - 2;
        if marker == 0xE1 && payload > 8 {
            let mut seg = vec![0u8; payload];
            f.read_exact(&mut seg).ok()?;
            scanned += payload as u64;
            if seg.starts_with(b"Exif\0\0") {
                if let Some(img) = exif_tiff_thumb(&seg[6..]) {
                    return Some(img);
                }
            }
        } else {
            f.seek(SeekFrom::Current(payload as i64)).ok()?;
            scanned += payload as u64;
        }
    }
    None
}

/// 解析 EXIF 里的 TIFF 头，找 IFD1 的 JPEG 缩略图。
fn exif_tiff_thumb(t: &[u8]) -> Option<DynamicImage> {
    if t.len() < 8 {
        return None;
    }
    let le = match &t[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    if read_u16_at(&t[2..4], le) != 42 {
        return None;
    }
    let ifd0 = read_u32_at(&t[4..8], le) as usize;
    if ifd0 + 2 > t.len() {
        return None;
    }
    let n = read_u16_at(&t[ifd0..ifd0 + 2], le) as usize;
    let next_pos = ifd0 + 2 + n * 12;
    if next_pos + 4 > t.len() {
        return None;
    }
    let ifd1 = read_u32_at(&t[next_pos..next_pos + 4], le) as usize;
    if ifd1 == 0 || ifd1 + 2 > t.len() {
        return None;
    }
    let n1 = read_u16_at(&t[ifd1..ifd1 + 2], le) as usize;
    let mut off = 0usize;
    let mut len = 0usize;
    for i in 0..n1 {
        let p = ifd1 + 2 + i * 12;
        if p + 12 > t.len() {
            break;
        }
        let tag = read_u16_at(&t[p..p + 2], le);
        let cnt = read_u32_at(&t[p + 4..p + 8], le) as usize;
        if cnt != 1 {
            continue;
        }
        let v = read_u32_at(&t[p + 8..p + 12], le) as usize;
        if tag == 0x0201 {
            off = v;
        } else if tag == 0x0202 {
            len = v;
        }
    }
    if off != 0 && len > 32 && off.checked_add(len)? <= t.len() {
        let jpeg = &t[off..off + len];
        if jpeg[0] == 0xFF && jpeg[1] == 0xD8 {
            if let Ok(img) = image::load_from_memory(jpeg) {
                return Some(img);
            }
        }
    }
    None
}