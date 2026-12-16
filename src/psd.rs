//! PSD（8BPS）合成图解码。
//!
//! image 0.25 已经移除了 PSD 解码器，所以这里按 Adobe PSD 规范直接读文件尾部的
//! 「合成图」数据（不解析图层）。支持：
//! - RGB / RGBA、灰度、CMYK、索引色
//! - 8 位、16 位
//! - 压缩方式：raw(0)、PackBits RLE(1)、ZIP(2)、ZIP+预测(3，8 位)
//!
//! 只 seek 跳过前面的资源段和图层段，不把整个 PSD（可能几百 MB）读进内存。

use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use image::RgbaImage;

pub fn is_psd(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && &bytes[..4] == b"8BPS"
}

/// 直接读磁盘上的 PSD：只读文件头 + 合成图数据段。
pub fn decode_file(path: &Path) -> Option<RgbaImage> {
    let f = File::open(path).ok()?;
    let mut r = BufReader::with_capacity(64 * 1024, f);
    decode_stream(&mut r).ok()
}

/// 压缩包里的 PSD：整份字节已在内存里。
pub fn decode_bytes(bytes: &[u8]) -> Option<RgbaImage> {
    let mut cur = Cursor::new(bytes);
    decode_stream(&mut cur).ok()
}

fn read_u16<R: Read>(r: &mut R) -> Option<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b).ok()?;
    Some(u16::from_be_bytes(b))
}

fn read_u32<R: Read>(r: &mut R) -> Option<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).ok()?;
    Some(u32::from_be_bytes(b))
}

fn skip<R: Read + Seek>(r: &mut R, n: u64) -> Option<()> {
    r.seek(SeekFrom::Current(i64::try_from(n).ok()?)).ok()?;
    Some(())
}

fn decode_stream<R: Read + Seek>(r: &mut R) -> Result<RgbaImage, String> {
    let mut sig = [0u8; 4];
    r.read_exact(&mut sig).map_err(|e| format!("读取 PSD 头失败：{e}"))?;
    if &sig != b"8BPS" {
        return Err("不是 PSD 文件".into());
    }
    let version = read_u16(r).ok_or("PSD 头不完整")?;
    if version != 1 {
        return Err(format!("暂不支持 PSD 版本 {version}（PSB）"));
    }
    skip(r, 6).ok_or("PSD 头不完整")?; // 6 字节保留区
    let channels_raw = read_u16(r).ok_or("PSD 头不完整")? as i16;
    let channels = (channels_raw as i32).unsigned_abs() as usize;
    let height = read_u32(r).ok_or("PSD 头不完整")? as usize;
    let width = read_u32(r).ok_or("PSD 头不完整")? as usize;
    let depth = read_u16(r).ok_or("PSD 头不完整")?;
    let mode = read_u16(r).ok_or("PSD 头不完整")?;

    if width == 0 || height == 0 || width > 100_000 || height > 100_000 {
        return Err(format!("PSD 尺寸异常：{width}×{height}"));
    }
    let pixels = width
        .checked_mul(height)
        .filter(|p| *p <= 300_000_000)
        .ok_or_else(|| format!("PSD 尺寸过大：{width}×{height}"))?;
    if !(1..=56).contains(&channels) {
        return Err(format!("PSD 通道数异常：{channels}"));
    }
    let bps: usize = match depth {
        8 => 1,
        16 => 2,
        other => return Err(format!("暂不支持 {other} 位 PSD")),
    };
    let color_channels: usize = match mode {
        1 => 1, // 灰度
        2 => 1, // 索引色
        3 => 3, // RGB
        4 => 4, // CMYK
        other => return Err(format!("暂不支持这种 PSD 颜色模式（{other}）")),
    };
    if channels < color_channels {
        return Err("PSD 通道数与颜色模式不符".into());
    }
    // 第 color_channels 个通道（如果有）当透明度：RGB(3)=A，灰度(1)=A，CMYK(4)=A
    let has_alpha = channels > color_channels;
    let needed = color_channels + usize::from(has_alpha);

    // 颜色模式数据段（索引色的调色板在这里）
    let color_len = read_u32(r).ok_or("PSD 不完整（颜色模式段）")? as u64;
    let mut palette: Vec<u8> = Vec::new();
    if mode == 2 {
        if color_len < 768 {
            return Err("索引色 PSD 缺少调色板".into());
        }
        let mut pal = vec![0u8; 768];
        r.read_exact(&mut pal).map_err(|e| format!("读取调色板失败：{e}"))?;
        palette = pal;
        skip(r, color_len - 768).ok_or("PSD 不完整（调色板）")?;
    } else {
        skip(r, color_len).ok_or("PSD 不完整（颜色模式段）")?;
    }
    // 图像资源段
    let res_len = read_u32(r).ok_or("PSD 不完整（图像资源段）")? as u64;
    skip(r, res_len).ok_or("PSD 不完整（图像资源段）")?;
    // 图层与蒙版信息段
    let layer_len = read_u32(r).ok_or("PSD 不完整（图层段）")? as u64;
    skip(r, layer_len).ok_or("PSD 不完整（图层段）")?;

    // 合成图数据段
    let compression = read_u16(r).ok_or("PSD 不完整（图像数据）")?;
    let row_bytes = width
        .checked_mul(bps)
        .ok_or("PSD 行宽溢出")?;
    let plane_bytes = row_bytes.checked_mul(height).ok_or("PSD 数据大小溢出")?;
    let _ = pixels;

    let mut planes: Vec<Vec<u8>> = Vec::with_capacity(needed);

    match compression {
        0 => {
            for c in 0..channels {
                if c < needed {
                    let mut buf = vec![0u8; plane_bytes];
                    r.read_exact(&mut buf)
                        .map_err(|e| format!("读取 PSD 像素失败：{e}"))?;
                    planes.push(buf);
                } else {
                    skip(r, plane_bytes as u64).ok_or("PSD 数据不完整")?;
                }
            }
        }
        1 => {
            // RLE：先是 channels × height 个 u16 的每行压缩字节数，再是每行 PackBits 数据
            let table_len = channels
                .checked_mul(height)
                .and_then(|n| n.checked_mul(2))
                .ok_or("PSD RLE 表过大")?;
            let mut table = vec![0u8; table_len];
            r.read_exact(&mut table)
                .map_err(|e| format!("读取 PSD RLE 行表失败：{e}"))?;
            let counts: Vec<u16> = table
                .chunks_exact(2)
                .map(|b| u16::from_be_bytes([b[0], b[1]]))
                .collect();
            let mut packed: Vec<u8> = Vec::new();
            for c in 0..channels {
                if c < needed {
                    let mut plane = vec![0u8; plane_bytes];
                    for y in 0..height {
                        let count = counts[c * height + y] as usize;
                        // 单行压缩数据不会超过原行宽的 2 倍（PackBits 最坏 64/65 膨胀）
                        if count as u64 > row_bytes as u64 * 2 + 1024 {
                            return Err("PSD RLE 行长度异常".into());
                        }
                        packed.resize(count, 0);
                        r.read_exact(&mut packed)
                            .map_err(|e| format!("读取 PSD RLE 数据失败：{e}"))?;
                        let dst = &mut plane[y * row_bytes..(y + 1) * row_bytes];
                        unpack_bits(&packed, dst);
                    }
                    planes.push(plane);
                } else {
                    let total: u64 = counts[c * height..(c + 1) * height]
                        .iter()
                        .map(|n| *n as u64)
                        .sum();
                    skip(r, total).ok_or("PSD RLE 数据不完整")?;
                }
            }
        }
        2 | 3 => {
            if compression == 3 && bps > 1 {
                return Err("暂不支持 16 位 ZIP 预测压缩的 PSD".into());
            }
            let mut comp = Vec::new();
            r.read_to_end(&mut comp)
                .map_err(|e| format!("读取 PSD 压缩数据失败：{e}"))?;
            let mut raw = Vec::with_capacity(channels * plane_bytes);
            let mut dec = flate2::read::ZlibDecoder::new(&comp[..]);
            dec.read_to_end(&mut raw)
                .map_err(|e| format!("解压 PSD 数据失败：{e}"))?;
            if raw.len() < channels * plane_bytes {
                return Err("PSD 解压后数据长度不足".into());
            }
            if compression == 3 {
                // 预测：每行内逐字节差分，还原时做累加（8 位）
                for c in 0..needed {
                    let plane = &mut raw[c * plane_bytes..(c + 1) * plane_bytes];
                    for y in 0..height {
                        let row = &mut plane[y * row_bytes..(y + 1) * row_bytes];
                        for x in 1..row_bytes {
                            row[x] = row[x].wrapping_add(row[x - 1]);
                        }
                    }
                }
            }
            for c in 0..needed {
                planes.push(raw[c * plane_bytes..(c + 1) * plane_bytes].to_vec());
            }
        }
        other => return Err(format!("不支持的 PSD 压缩方式（{other}）")),
    }

    if planes.len() < needed {
        return Err("PSD 通道数据不完整".into());
    }

    // 16 位通道：大端两个字节，取高字节缩到 8 位
    if bps == 2 {
        for plane in planes.iter_mut() {
            let src = &*plane;
            let mut out = Vec::with_capacity(src.len() / 2);
            for pair in src.chunks_exact(2) {
                out.push(pair[0]);
            }
            *plane = out;
        }
    }

    let alpha_plane = if has_alpha { planes.get(color_channels) } else { None };
    let mut rgba = vec![0u8; pixels * 4];

    match mode {
        3 => {
            // RGB
            let (r, g, b) = (&planes[0], &planes[1], &planes[2]);
            for i in 0..pixels {
                let o = i * 4;
                rgba[o] = r[i];
                rgba[o + 1] = g[i];
                rgba[o + 2] = b[i];
                rgba[o + 3] = alpha_plane.map(|a| a[i]).unwrap_or(255);
            }
        }
        1 => {
            // 灰度
            let gray = &planes[0];
            let a = alpha_plane.or_else(|| if planes.len() > 1 { Some(&planes[1]) } else { None });
            for i in 0..pixels {
                let o = i * 4;
                let v = gray[i];
                rgba[o] = v;
                rgba[o + 1] = v;
                rgba[o + 2] = v;
                rgba[o + 3] = a.map(|p| p[i]).unwrap_or(255);
            }
        }
        4 => {
            // CMYK：PSD 里的通道是「反相」存的无墨值，直接相乘即可近似转 RGB
            let (c, m, y, k) = (&planes[0], &planes[1], &planes[2], &planes[3]);
            for i in 0..pixels {
                let o = i * 4;
                let kk = k[i] as u16;
                rgba[o] = ((c[i] as u16 * kk + 127) / 255) as u8;
                rgba[o + 1] = ((m[i] as u16 * kk + 127) / 255) as u8;
                rgba[o + 2] = ((y[i] as u16 * kk + 127) / 255) as u8;
                rgba[o + 3] = alpha_plane.map(|a| a[i]).unwrap_or(255);
            }
        }
        _ => {
            // 索引色
            let idx = &planes[0];
            for i in 0..pixels {
                let o = i * 4;
                let p = idx[i] as usize * 3;
                if p + 2 < palette.len() {
                    rgba[o] = palette[p];
                    rgba[o + 1] = palette[p + 1];
                    rgba[o + 2] = palette[p + 2];
                }
                rgba[o + 3] = alpha_plane.map(|a| a[i]).unwrap_or(255);
            }
        }
    }

    RgbaImage::from_raw(width as u32, height as u32, rgba)
        .ok_or_else(|| "PSD 像素缓冲尺寸不符".into())
}

/// PackBits（RLE）解压到 dst，返回解出的字节数；dst 满了就停。
fn unpack_bits(src: &[u8], dst: &mut [u8]) -> usize {
    let mut i = 0usize;
    let mut o = 0usize;
    while i < src.len() && o < dst.len() {
        let n = src[i] as i8;
        i += 1;
        if n >= 0 {
            let count = n as usize + 1;
            let avail = (src.len() - i).min(dst.len() - o).min(count);
            dst[o..o + avail].copy_from_slice(&src[i..i + avail]);
            i = (i + count).min(src.len());
            o += avail;
        } else if n != -128 {
            let count = (1 - n as i32) as usize;
            if i >= src.len() {
                break;
            }
            let v = src[i];
            i += 1;
            let take = count.min(dst.len() - o);
            dst[o..o + take].fill(v);
            o += take;
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_psd(w: u16, h: u16, channels: u16, depth: u16, mode: u16, comp: u16, data: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"8BPS");
        v.extend_from_slice(&1u16.to_be_bytes());
        v.extend_from_slice(&[0u8; 6]);
        v.extend_from_slice(&channels.to_be_bytes());
        v.extend_from_slice(&(h as u32).to_be_bytes());
        v.extend_from_slice(&(w as u32).to_be_bytes());
        v.extend_from_slice(&depth.to_be_bytes());
        v.extend_from_slice(&mode.to_be_bytes());
        v.extend_from_slice(&0u32.to_be_bytes()); // color mode data
        v.extend_from_slice(&0u32.to_be_bytes()); // image resources
        v.extend_from_slice(&0u32.to_be_bytes()); // layer & mask
        v.extend_from_slice(&comp.to_be_bytes());
        v.extend_from_slice(data);
        v
    }

    fn pack_row(row: &[u8]) -> Vec<u8> {
        // 每行都按 literal 打包（每段最多 128 字节）
        let mut out = Vec::new();
        for chunk in row.chunks(128) {
            out.push((chunk.len() - 1) as u8);
            out.extend_from_slice(chunk);
        }
        out
    }

    fn rle_psd(w: u16, h: u16, channels: u16, depth: u16, mode: u16, planes: &[&[u8]]) -> Vec<u8> {
        let bps = (depth / 8) as usize;
        let row_bytes = w as usize * bps;
        let mut rows: Vec<Vec<u8>> = Vec::new();
        let mut counts: Vec<u16> = Vec::new();
        for plane in planes {
            for y in 0..h as usize {
                let p = pack_row(&plane[y * row_bytes..(y + 1) * row_bytes]);
                counts.push(p.len() as u16);
                rows.push(p);
            }
        }
        let mut data = Vec::new();
        for c in counts {
            data.extend_from_slice(&c.to_be_bytes());
        }
        for r in rows {
            data.extend_from_slice(&r);
        }
        let _ = channels;
        make_psd(w, h, channels, depth, mode, 1, &data)
    }

    #[test]
    fn rgb8_raw() {
        let r = [255u8, 0, 0, 255];
        let g = [0u8, 255, 0, 255];
        let b = [0u8, 0, 255, 255];
        let data = [r, g, b].concat();
        let psd = make_psd(2, 2, 3, 8, 3, 0, &data);
        let img = decode_bytes(&psd).unwrap();
        assert_eq!(img.as_raw(), &vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255]);
    }

    #[test]
    fn rgb8_rle() {
        let r = [10u8, 20, 30, 40];
        let g = [50u8, 60, 70, 80];
        let b = [90u8, 100, 110, 120];
        let psd = rle_psd(2, 2, 3, 8, 3, &[&r, &g, &b]);
        let img = decode_bytes(&psd).unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [10, 50, 90, 255]);
        assert_eq!(img.get_pixel(1, 0).0, [20, 60, 100, 255]);
        assert_eq!(img.get_pixel(1, 1).0, [40, 80, 120, 255]);
    }

    #[test]
    fn rgb8_zip_and_prediction() {
        use flate2::write::ZlibEncoder;
        use std::io::Write;
        let r = [10u8, 20, 30, 40];
        let g = [50u8, 60, 70, 80];
        let b = [90u8, 100, 110, 120];
        let raw = [&r[..], &g[..], &b[..]].concat();
        let mut enc = ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&raw).unwrap();
        let z = enc.finish().unwrap();
        let img = decode_bytes(&make_psd(2, 2, 3, 8, 3, 2, &z)).unwrap();
        assert_eq!(img.get_pixel(1, 1).0, [40, 80, 120, 255]);

        // 预测：每行内做差分
        let mut pred = raw.clone();
        for plane in pred.chunks_mut(4) {
            for row in plane.chunks_mut(2) {
                for x in (1..row.len()).rev() {
                    row[x] = row[x].wrapping_sub(row[x - 1]);
                }
            }
        }
        let mut enc = ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&pred).unwrap();
        let z = enc.finish().unwrap();
        let img = decode_bytes(&make_psd(2, 2, 3, 8, 3, 3, &z)).unwrap();
        assert_eq!(img.get_pixel(1, 1).0, [40, 80, 120, 255]);
    }

    #[test]
    fn rgba8_raw_and_rgb16_raw() {
        let r = [255u8, 0, 0, 255];
        let g = [0u8, 255, 0, 255];
        let b = [0u8, 0, 255, 255];
        let a = [128u8, 255, 0, 200];
        let data = [&r[..], &g[..], &b[..], &a[..]].concat();
        let img = decode_bytes(&make_psd(2, 2, 4, 8, 3, 0, &data)).unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [255, 0, 0, 128]);
        assert_eq!(img.get_pixel(1, 1).0, [255, 255, 255, 200]);

        // 16 位 RGB 大端：R=0x8000 G=0xFFFF B=0x0001
        let data16 = [0x80u8, 0x00, 0xFF, 0xFF, 0x00, 0x01];
        let img = decode_bytes(&make_psd(1, 1, 3, 16, 3, 0, &data16)).unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [0x80, 0xFF, 0x00, 255]);
    }
}