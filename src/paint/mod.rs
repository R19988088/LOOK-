//! SAI / SAI2 / SSSP 画稿读取：从 ZSDesk 的 `zsdesk-paint-formats` 摘出来的纯读取部分。
//!
//! - `.sai`：SAI 1 的分页加密容器，逐块解密后把可见图层合成整张画布；
//! - `.sai2`：优先读文件里已经合好的 `intg`（dpcm），没有才走旧标记格式；
//! - `.sssp`：本质是 OpenRaster 的 zip（`stack.xml` + `data/*.png`），有 `mergedimage.png`
//!   就直接用，没有才按图层合成。
//!
//! 这里只做纯 CPU 解码，不碰 COM/WIC，也不自己落缓存——缩略图缓存统一由 `decode.rs` 管。

use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

mod adjust;
mod sai_key;

type Rgba = (u32, u32, Vec<u8>);

/// 这些扩展名需要走本模块，而不是 `image` crate。
pub fn is_paint_ext(ext: &str) -> bool {
    matches!(ext, "sai" | "sai2" | "sssp")
}

/// Full canvas for the QuickLook bridge. Unlike [`thumbnail`] this never
/// shrinks and, where the format stores a merged canvas (`sai2` `intg`,
/// OpenRaster `mergedimage.png`), returns that canvas at its native size.
pub fn full_image(path: &Path) -> Option<Rgba> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "sai2" => sai2_full(path),
        "sai" => sai1_full(path),
        "sssp" => sssp_full(path),
        _ => None,
    }
}

/// Ready-to-paint RGBA (straight alpha), at most `max` pixels on the long side.
/// 只读文件里自带的小预览，永远不解整张画布——缩略图必须快。
pub fn thumbnail(path: &Path, max: u32) -> Option<Rgba> {
    let max = max.clamp(16, 1024);
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let preview = match ext.as_str() {
        "sssp" => sssp_preview(path)?,
        "sai2" => sai2_preview(path)?,
        "sai" => sai1_preview(path)?,
        _ => return None,
    };
    Some(shrink(preview, max))
}

// ---------------------------------------------------------------------------
// SSSP: OpenRaster 的 zip 容器（`mergedimage.png` 或 `data/*.png` 图层）。
// 旧的 SQLite 变体不再支持，遇到就直接失败，不拖累整页解码。
// ---------------------------------------------------------------------------

fn sssp_preview(path: &Path) -> Option<Rgba> {
    let mut probe = File::open(path).ok()?;
    let mut magic = [0u8; 4];
    if probe.read_exact(&mut magic).is_ok() && &magic == b"PK\x03\x04" {
        return sssp_zip_preview(path);
    }
    None
}

fn sssp_full(path: &Path) -> Option<Rgba> {
    let mut probe = File::open(path).ok()?;
    let mut magic = [0u8; 4];
    if probe.read_exact(&mut magic).is_err() || &magic != b"PK\x03\x04" {
        return sssp_preview(path);
    }
    sssp_zip_full(path)
}

/// Full-size SSSP canvas. `Thumbnails/thumbnail.png` is deliberately skipped:
/// it is the low-resolution preview the user is trying to avoid. When there is
/// no merged image, use the largest layer PNG at its native size instead.
fn sssp_zip_full(path: &Path) -> Option<Rgba> {
    let file = File::open(path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let names: Vec<String> = archive
        .file_names()
        .filter_map(|name| name.ok().map(|name| name.to_string()))
        .collect();
    for wanted_name in ["mergedimage.png", "mergedimage.jpg"] {
        let Some(name) = names.iter().find(|name| name.eq_ignore_ascii_case(wanted_name)) else {
            continue;
        };
        let Ok(mut entry) = archive.by_name(name) else { continue };
        let mut bytes = Vec::new();
        if entry.read_to_end(&mut bytes).is_err() {
            continue;
        }
        if let Some(image) = img_rgba(&bytes) {
            return Some(image);
        }
    }

    if let Some(image) = sssp_zip_composite(&mut archive) {
        return Some(image);
    }

    let stack = archive.by_name("stack.xml").ok().and_then(|mut entry| {
        let mut xml = String::new();
        entry.read_to_string(&mut xml).ok().map(|_| xml)
    });
    let sources: Vec<String> = stack
        .as_deref()
        .map(|xml| {
            xml.match_indices("src=\"")
                .filter_map(|(offset, _)| {
                    let rest = &xml[offset + 5..];
                    rest.find('"').map(|end| rest[..end].to_string())
                })
                .filter(|source| source.to_ascii_lowercase().ends_with(".png"))
                .collect()
        })
        .unwrap_or_default();
    let mut candidates: Vec<(u64, String)> = Vec::new();
    for index in 0..archive.len() {
        let Ok(entry) = archive.by_index(index) else { continue };
        let name = entry.name().ok().map(|name| name.to_string()).unwrap_or_default();
        let lower = name.to_ascii_lowercase();
        if !lower.ends_with(".png") || lower.contains("thumbnail") {
            continue;
        }
        if !sources.is_empty() && !sources.iter().any(|source| source == &name) {
            continue;
        }
        candidates.push((entry.size(), name));
    }
    candidates.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    for (_, name) in candidates {
        let Ok(mut entry) = archive.by_name(&name) else { continue };
        let mut bytes = Vec::new();
        if entry.read_to_end(&mut bytes).is_err() {
            continue;
        }
        if let Some(image) = img_rgba(&bytes) {
            return Some(image);
        }
    }
    None
}

struct SsspLayer {
    src: String,
    x: i32,
    y: i32,
    opacity: f32,
    visible: bool,
    kind: String,
    id: String,
}

fn sssp_zip_composite(archive: &mut zip::ZipArchive<File>) -> Option<Rgba> {
    use rayon::prelude::*;
    let adjustments: HashMap<String, serde_json::Value> = archive
        .by_name("sutu_meta.json")
        .ok()
        .and_then(|mut entry| {
            let mut text = String::new();
            entry.read_to_string(&mut text).ok()?;
            let value: serde_json::Value = serde_json::from_str(&text).ok()?;
            let map = value.get("adjustmentLayers")?.as_object()?;
            Some(
                map.iter()
                    .filter_map(|(id, layer)| layer.get("payload").map(|payload| (id.clone(), payload.clone())))
                    .collect(),
            )
        })
        .unwrap_or_default();
    let xml = archive.by_name("stack.xml").ok().and_then(|mut entry| {
        let mut xml = String::new();
        entry.read_to_string(&mut xml).ok().map(|_| xml)
    })?;
    let image_tag = xml.split('<').find(|tag| tag.starts_with("image "))?;
    let width = xml_attr(image_tag, "w")?.parse::<u32>().ok()?;
    let height = xml_attr(image_tag, "h")?.parse::<u32>().ok()?;
    if width == 0 || height == 0 || (width as usize) * (height as usize) > (1 << 26) {
        return None;
    }

    let mut layers: Vec<SsspLayer> = Vec::new();
    let mut search = xml.as_str();
    while let Some(start) = search.find("<layer ") {
        let tag = &search[start..];
        let end = tag.find('>')?;
        let tag = &tag[..end];
        layers.push(SsspLayer {
            src: xml_attr(tag, "src").unwrap_or_default(),
            x: xml_attr(tag, "x").and_then(|value| value.parse::<i32>().ok()).unwrap_or(0),
            y: xml_attr(tag, "y").and_then(|value| value.parse::<i32>().ok()).unwrap_or(0),
            opacity: xml_attr(tag, "opacity").and_then(|value| value.parse::<f32>().ok()).unwrap_or(1.0).clamp(0.0, 1.0),
            visible: xml_attr(tag, "visibility").map(|value| value != "hidden").unwrap_or(true),
            kind: xml_attr(tag, "sutu:type").unwrap_or_default(),
            id: xml_attr(tag, "sutu:id").unwrap_or_default(),
        });
        search = &search[start + 7..];
    }

    let mut canvas = vec![0u8; width as usize * height as usize * 4];
    let mut loaded = false;
    // Layer order in the XML is top-to-bottom; composite from bottom to top.
    for layer in layers.into_iter().rev() {
        if !layer.visible {
            continue;
        }
        if layer.kind == "adjustment" {
            if let Some(payload) = adjustments.get(&layer.id) {
                adjust::apply_payload(&mut canvas, width as usize, height as usize, payload, layer.opacity);
                loaded = true;
            }
            continue;
        }
        let (src, x, y, opacity) = (layer.src, layer.x, layer.y, layer.opacity);
        if src.is_empty() || !src.to_ascii_lowercase().ends_with(".png") {
            continue;
        }
        let Ok(mut entry) = archive.by_name(&src) else { continue };
        let mut bytes = Vec::new();
        if entry.read_to_end(&mut bytes).is_err() {
            continue;
        }
        let Some((layer_width, layer_height, rgba)) = img_rgba(&bytes) else {
            continue;
        };
        loaded = true;
        let blend = |dst: &mut [u8], source: &[u8], alpha_scale: f32| {
            let source_alpha = source[3] as f32 / 255.0 * alpha_scale;
            if source_alpha <= 0.0 {
                return;
            }
            // 常见情况：不透明图层整片盖上去，直接复制，省掉每像素的浮点混合
            if alpha_scale >= 0.999 && source[3] == 255 {
                dst.copy_from_slice(source);
                return;
            }
            let destination_alpha = dst[3] as f32 / 255.0;
            let out_alpha = source_alpha + destination_alpha * (1.0 - source_alpha);
            if out_alpha <= 0.0 {
                return;
            }
            for channel in 0..3 {
                let source_channel = source[channel] as f32;
                let destination_channel = dst[channel] as f32;
                dst[channel] = ((source_channel * source_alpha
                    + destination_channel * destination_alpha * (1.0 - source_alpha))
                    / out_alpha)
                    .round()
                    .min(255.0) as u8;
            }
            dst[3] = (out_alpha * 255.0).round().min(255.0) as u8;
        };

        let y0 = y.max(0) as usize;
        let y1 = (y + layer_height as i32).min(height as i32).max(0) as usize;
        let x0 = x.max(0) as usize;
        let x1 = (x + layer_width as i32).min(width as i32).max(0) as usize;
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        // 4961×3508 的整页合成按行丢给 rayon，多核一起混；原来单线程逐像素要一大截时间
        canvas
            .par_chunks_mut(width as usize * 4)
            .enumerate()
            .for_each(|(cy, row)| {
                if cy < y0 || cy >= y1 {
                    return;
                }
                let source_y = (cy as i32 - y) as usize;
                for cx in x0..x1 {
                    let source_x = (cx as i32 - x) as usize;
                    let source = (source_y * layer_width as usize + source_x) * 4;
                    let target = cx * 4;
                    blend(
                        &mut row[target..target + 4],
                        &rgba[source..source + 4],
                        opacity,
                    );
                }
            });
    }
    loaded.then_some((width, height, canvas))
}

fn xml_attr(tag: &str, key: &str) -> Option<String> {
    let needle = format!("{}=\"", key);
    let start = tag.find(&needle)? + needle.len();
    let rest = &tag[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// Current SSSP files are ZIP/OpenRaster containers: a thumbnail, a merged
/// image, or one layer PNG inside `data/`. Older files were SQLite.
fn sssp_zip_preview(path: &Path) -> Option<Rgba> {
    let file = File::open(path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    for name in ["Thumbnails/thumbnail.png", "thumbnails/thumbnail.png", "mergedimage.png", "mergedimage.jpg"] {
        if let Ok(mut entry) = archive.by_name(name) {
            let mut bytes = Vec::new();
            if entry.read_to_end(&mut bytes).is_ok() {
                if let Some(image) = img_rgba(&bytes) {
                    return Some(image);
                }
            }
        }
    }
    // No merged image: use the largest visible layer as the preview source.
    let stack = archive.by_name("stack.xml").ok().and_then(|mut entry| {
        let mut xml = String::new();
        entry.read_to_string(&mut xml).ok().map(|_| xml)
    });
    let sources: Vec<String> = stack
        .as_deref()
        .map(|xml| {
            xml.match_indices("src=\"")
                .filter_map(|(offset, _)| {
                    let rest = &xml[offset + 5..];
                    rest.find('"').map(|end| rest[..end].to_string())
                })
                .filter(|source| source.to_ascii_lowercase().ends_with(".png"))
                .collect()
        })
        .unwrap_or_default();
    let mut candidates: Vec<(u64, String)> = Vec::new();
    for index in 0..archive.len() {
        let Ok(entry) = archive.by_index(index) else { continue };
        let name = entry.name().ok().map(|name| name.to_string()).unwrap_or_default();
        if !name.to_ascii_lowercase().ends_with(".png") {
            continue;
        }
        if !sources.is_empty() && !sources.iter().any(|source| source == &name) {
            continue;
        }
        candidates.push((entry.size(), name));
    }
    candidates.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    for (_, name) in candidates {
        if let Ok(mut entry) = archive.by_name(&name) {
            let mut bytes = Vec::new();
            if entry.read_to_end(&mut bytes).is_ok() {
                if let Some(image) = img_rgba(&bytes) {
                    return Some(image);
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// SAI 2: `thum` block compressed with SAI's `jssf` (a JPEG variant).
// ---------------------------------------------------------------------------

fn sai2_preview(path: &Path) -> Option<Rgba> {
    let (data, _, _) = sai2_block(path, b"thum")?;
    if data.len() < 12 || &data[8..12] != b"jssf" {
        return None;
    }
    let (width, height, rgb) = jssf_decode(&data[12..])?;
    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
    for (source, target) in rgb.chunks_exact(3).zip(rgba.chunks_exact_mut(4)) {
        target[0] = source[0];
        target[1] = source[1];
        target[2] = source[2];
        target[3] = 255;
    }
    let _ = (width, height);
    Some((width, height, rgba))
}

fn sai2_full(path: &Path) -> Option<Rgba> {
    let (data, width, height) = sai2_block(path, b"intg")?;
    if width == 0 || height == 0 {
        return None;
    }
    // 超过 4000 万像素的画布不整张合成：内存会翻到几百 MB，缩略图照常能看
    if u64::from(width) * u64::from(height) > 40_000_000 {
        return None;
    }
    let background = sai2_background_flags(path)?;
    // Real SAI2 stores the merged canvas as `dpcm` with a tile-size table;
    // the tiny generated samples written by the test program use the older
    // marker layout, so keep both readers.
    if let Some(pixels) = decode_dpcm(&data, width, height, background) {
        return Some((width, height, pixels));
    }
    decode_intg(&data, width, height).map(|pixels| (width, height, pixels))
}

fn sai2_background_flags(path: &Path) -> Option<u8> {
    let mut file = File::open(path).ok()?;
    let mut head = [0u8; 64];
    file.read_exact(&mut head).ok()?;
    (&head[0..16] == b"SAI-CANVAS-TYPE0").then_some(head[0x11])
}

/// SAI2 `dpcm`: 256×256 tiles, each tile starts with a 16-bit checksum and
/// contains `InputChannels` RLE-compressed 16-bit delta channels per row.
fn decode_dpcm(data: &[u8], width: u32, height: u32, background_flags: u8) -> Option<Vec<u8>> {
    if data.get(0..4) != Some(b"dpcm") {
        return None;
    }
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || w * h > (1 << 27) {
        return None;
    }
    let channels = if (background_flags & 7) == 0 { 4usize } else { 3 };
    let tiles_x = w.div_ceil(256);
    let tiles_y = h.div_ceil(256);
    let tile_count = tiles_x.checked_mul(tiles_y)?;
    let mut offset = 4;
    let mut tile_sizes = Vec::with_capacity(tile_count);
    for _ in 0..tile_count {
        let bytes = data.get(offset..offset + 4)?;
        tile_sizes.push(u32::from_le_bytes(bytes.try_into().ok()?) as usize);
        offset += 4;
    }
    let mut image = vec![0u8; w * h * 4]; // BGRA for the SAI delta math
    for tile_y in 0..tiles_y {
        let rows = (h - tile_y * 256).min(256);
        for tile_x in 0..tiles_x {
            let size = *tile_sizes.get(tile_y * tiles_x + tile_x)?;
            let tile = data.get(offset..offset + size)?;
            offset += size;
            let mut cursor = 2usize; // checksum
            let cols = (w - tile_x * 256).min(256);
            let mut previous_delta = vec![0i16; cols * 4];
            for row in 0..rows {
                let consumed = unpack_delta_rle16(
                    tile.get(cursor..)?,
                    &mut previous_delta,
                    cols,
                    4,
                    channels,
                );
                if consumed == 0 {
                    return None;
                }
                cursor += consumed;
                let row_y = tile_y * 256 + row;
                let row_x = tile_x * 256;
                let mut sum = [0u16; 4];
                let mut previous_above = [0u16; 4];
                for x in 0..cols {
                    let above = if row == 0 {
                        [0u16; 4]
                    } else {
                        let index = ((row_y - 1) * w + row_x + x) * 4;
                        [
                            image[index] as u16,
                            image[index + 1] as u16,
                            image[index + 2] as u16,
                            image[index + 3] as u16,
                        ]
                    };
                    let mut pixel = [0u8; 4];
                    for channel in 0..4 {
                        // Keep the exact 16-bit saturating sequence used by
                        // libsai. The 0xFF00 bias is not a no-op once the
                        // intermediate additions wrap/saturate.
                        let wrapped = sum[channel].wrapping_add(above[channel]);
                        let subtracted = if wrapped < previous_above[channel] {
                            0
                        } else {
                            wrapped - previous_above[channel]
                        };
                        let biased = if 0xFF00u16 > u16::MAX - subtracted {
                            u16::MAX
                        } else {
                            subtracted + 0xFF00
                        };
                        let unbiased = if biased < 0xFF00 { 0 } else { biased - 0xFF00 };
                        let delta = previous_delta[x * 4 + channel];
                        sum[channel] = unbiased.wrapping_add(delta as u16);
                        pixel[channel] = if sum[channel] > 255 { 255 } else { sum[channel] as u8 };
                    }
                    previous_above = above;
                    let target = (row_y * w + row_x + x) * 4;
                    image[target..target + 4].copy_from_slice(&pixel);
                }
            }
        }
        // End-of-row marker: high byte is the number of tiles in this row.
        let marker = data.get(offset..offset + 2)?;
        offset += 2;
        if marker[1] != (tiles_x & 0xFF) as u8 {
            return None;
        }
    }
    // BGRA -> straight RGBA.
    let mut rgba = vec![0u8; w * h * 4];
    for (source, target) in image.chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
        target[0] = source[2];
        target[1] = source[1];
        target[2] = source[0];
        target[3] = if channels == 4 { source[3] } else { 255 };
    }
    Some(rgba)
}

/// Port of libsai's `UnpackDeltaRLE16`. Returns consumed compressed bytes.
fn unpack_delta_rle16(
    source: &[u8],
    output: &mut [i16],
    pixel_count: usize,
    output_channels: usize,
    input_channels: usize,
) -> usize {
    let mut position = 0usize;
    let mut remaining_bits = 0u32;
    let mut mask = 0u64;
    for channel in 0..input_channels {
        let mut count = 0usize;
        loop {
            while remaining_bits < 32 && position < source.len() {
                let take = if source.len() - position >= 4 {
                    4
                } else if source.len() - position >= 2 {
                    2
                } else {
                    1
                };
                let mut word = 0u64;
                for byte in 0..take {
                    word |= (source[position + byte] as u64) << (byte * 8);
                }
                position += take;
                mask |= word << remaining_bits;
                remaining_bits += (take * 8) as u32;
            }
            if mask == 0 {
                return 0;
            }
            let first = mask.trailing_zeros();
            if first >= 16 {
                return 0;
            }
            let after = mask >> (first + 1);
            let opcode = (2 * first) + (after & 1) as u32;
            if remaining_bits < 2 + first {
                return 0;
            }
            remaining_bits -= 2 + first;
            mask = after >> 1;

            match opcode {
                0 => {
                    if count < pixel_count {
                        output[count * output_channels + channel] = 0;
                    }
                    count += 1;
                }
                1..=14 => {
                    let bit = (mask >> opcode) & 1;
                    let active_mask: i32 = if bit != 0 { -1 } else { 0 };
                    let low_mask = (1u64 << opcode) - 1;
                    let low = (mask & low_mask) as i32;
                    let value = (active_mask & 1) + (active_mask ^ (((1 << opcode) | low) - 1));
                    if remaining_bits < opcode + 1 {
                        return 0;
                    }
                    remaining_bits -= opcode + 1;
                    mask >>= opcode + 1;
                    if count < pixel_count {
                        output[count * output_channels + channel] = value as i16;
                    }
                    count += 1;
                }
                _ => {
                    let run = ((mask & 0x7F) + 8) as usize;
                    if remaining_bits < 7 {
                        return 0;
                    }
                    remaining_bits -= 7;
                    mask >>= 7;
                    let end = count.saturating_add(run).min(pixel_count);
                    while count < end {
                        output[count * output_channels + channel] = 0;
                        count += 1;
                    }
                }
            }
            if count >= pixel_count {
                break;
            }
        }
    }
    position.saturating_sub((remaining_bits / 8) as usize)
}

/// Reads one top-level SAI2 block (`thum`, `intg`, …) and the canvas size.
fn sai2_block(path: &Path, tag: &[u8; 4]) -> Option<(Vec<u8>, u32, u32)> {
    let mut file = File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let mut head = [0u8; 64];
    file.read_exact(&mut head).ok()?;
    if &head[0..16] != b"SAI-CANVAS-TYPE0" {
        return None;
    }
    let width = u32::from_le_bytes(head[0x14..0x18].try_into().ok()?);
    let height = u32::from_le_bytes(head[0x18..0x1c].try_into().ok()?);
    let count = u32::from_le_bytes(head[0x20..0x24].try_into().ok()?) as usize;
    if count == 0 || count > 100_000 || 64 + (count as u64) * 16 > size {
        return None;
    }
    let mut table = vec![0u8; count * 16];
    file.read_exact(&mut table).ok()?;
    let mut entries: Vec<([u8; 4], u64)> = Vec::with_capacity(count);
    for chunk in table.chunks_exact(16) {
        let offset = u64::from_le_bytes(chunk[8..16].try_into().ok()?);
        if offset >= size {
            return None;
        }
        entries.push((chunk[0..4].try_into().ok()?, offset));
    }
    let mut offsets: Vec<u64> = entries.iter().map(|(_, offset)| *offset).collect();
    offsets.push(size);
    offsets.sort_unstable();
    let (_, offset) = entries.iter().find(|(entry, _)| entry == tag)?;
    let end = offsets.iter().copied().find(|value| *value > *offset).unwrap_or(size);
    let length = end.checked_sub(*offset)?;
    if length == 0 || length > (1 << 31) {
        return None;
    }
    let mut data = vec![0u8; length as usize];
    file.seek(SeekFrom::Start(*offset)).ok()?;
    file.read_exact(&mut data).ok()?;
    Some((data, width, height))
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    acc: u64,
    have: u32,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, acc: 0, have: 0 }
    }

    fn bytes_used(&self) -> usize {
        self.pos - (self.have / 8) as usize
    }

    fn refill(&mut self) {
        while self.have <= 56 {
            let byte = self.data.get(self.pos).copied().unwrap_or(0);
            self.pos += 1;
            self.acc |= (byte as u64) << self.have;
            self.have += 8;
        }
    }

    fn take(&mut self, n: u32) -> u32 {
        let value = (self.acc & ((1u64 << n) - 1)) as u32;
        self.acc >>= n;
        self.have -= n;
        value
    }

    fn zeros_then_one(&mut self) -> Option<u32> {
        let zeros = (self.acc as u32).trailing_zeros();
        if zeros >= 8 {
            return None;
        }
        self.take(zeros + 1);
        Some(zeros)
    }
}

fn decode_residuals(data: &[u8], count: usize, planes: usize) -> (Vec<i16>, usize) {
    let mut out = vec![0i16; count * 4];
    let mut bits = Bits::new(data);
    for channel in 0..planes {
        let mut i = 0;
        while i < count {
            bits.refill();
            let Some(zeros) = bits.zeros_then_one() else { break };
            let code = zeros * 2 + bits.take(1);
            match code {
                0 => i += 1,
                1..=14 => {
                    let low = bits.take(code);
                    let negative = bits.take(1) == 1;
                    let magnitude = ((1u32 << code) + low - 1) as i32;
                    if i < count {
                        out[i * 4 + channel] = (if negative { -magnitude } else { magnitude }) as i16;
                    }
                    i += 1;
                }
                _ => i += (bits.take(7) + 8) as usize,
            }
        }
    }
    (out, bits.bytes_used())
}

fn decode_intg(data: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let (w, h) = (width as usize, height as usize);
    if data.get(0..4) != Some(b"dpcm") {
        return None;
    }
    let (blocks_x, blocks_y) = (w.div_ceil(256), h.div_ceil(256));
    let start = 4 + blocks_x * blocks_y * 4;
    let mut last = false;
    for planes in [4usize, 3] {
        if let Some(pixels) = decode_intg_with(data, start, w, h, planes) {
            return Some(pixels);
        }
        last = true;
    }
    let _ = last;
    None
}

fn decode_intg_with(data: &[u8], start: usize, w: usize, h: usize, planes: usize) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || w * h > (1 << 27) {
        return None;
    }
    let (blocks_x, blocks_y) = (w.div_ceil(256), h.div_ceil(256));
    if blocks_x * blocks_y * planes * 2 > data.len() {
        return None;
    }
    let mut image = vec![0u8; w * h * 4];
    let mut offset = start;
    for by in 0..blocks_y {
        let rows = (h - by * 256).min(256);
        for bx in 0..blocks_x {
            if data.get(offset..offset + 2) != Some(&[0xFF, (bx & 0xFF) as u8]) {
                return None;
            }
            offset += 2;
            let cols = (w - bx * 256).min(256);
            let mut above = vec![[0i16; 4]; cols];
            for y in 0..rows {
                let (residuals, used) = decode_residuals(data.get(offset..)?, cols, planes);
                offset += used;
                let mut left = [0i16; 4];
                let mut up_left = [0i16; 4];
                let row = (by * 256 + y) * w + bx * 256;
                for x in 0..cols {
                    let up = above[x];
                    for c in 0..4 {
                        let predicted = (left[c] as u16)
                            .wrapping_add(up[c] as u16)
                            .saturating_sub(up_left[c] as u16)
                            .min(255);
                        left[c] = (predicted as i16).wrapping_add(residuals[x * 4 + c]);
                        above[x][c] = left[c].clamp(0, 255);
                    }
                    up_left = up;
                    let pixel = above[x];
                    let alpha = if planes == 4 { pixel[3] as u8 } else { 255 };
                    let target = (row + x) * 4;
                    image[target..target + 4]
                        .copy_from_slice(&[pixel[2] as u8, pixel[1] as u8, pixel[0] as u8, alpha]);
                }
            }
        }
        if data.get(offset..offset + 2) != Some(&[0xFF, (blocks_x & 0xFF) as u8]) {
            return None;
        }
        offset += 2;
    }
    Some(image)
}

fn jssf_decode(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    const ZIGZAG: [usize; 64] = [
        0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27,
        20, 13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58,
        59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
    ];
    const DC_L: ([u8; 16], &[u8]) = (
        [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0],
        &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
    );
    const DC_C: ([u8; 16], &[u8]) = (
        [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0],
        &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
    );
    const AC_L: ([u8; 16], &[u8]) = (
        [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d],
        &[
            0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61,
            0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52,
            0xd1, 0xf0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25,
            0x26, 0x27, 0x28, 0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45,
            0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64,
            0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83,
            0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99,
            0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6,
            0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3,
            0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8,
            0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
        ],
    );
    const AC_C: ([u8; 16], &[u8]) = (
        [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77],
        &[
            0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61,
            0x71, 0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33,
            0x52, 0xf0, 0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18,
            0x19, 0x1a, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44,
            0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63,
            0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a,
            0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97,
            0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4,
            0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca,
            0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7,
            0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
        ],
    );
    const QUANT: [[u8; 64]; 2] = [
        [
            2, 2, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 6, 6, 6, 6, 6, 6, 6, 6,
            6, 6, 6, 6, 6, 6, 6, 8, 8, 8, 8, 8, 8, 8, 9, 9, 9, 9, 9, 9, 10, 10, 10, 10, 10, 12, 12,
            12, 12, 14, 14, 14, 16, 16, 16,
        ],
        [
            6, 6, 6, 6, 6, 6, 8, 8, 8, 8, 9, 9, 9, 9, 9, 12, 12, 12, 12, 12, 12, 16, 16, 16, 16, 16,
            16, 16, 19, 19, 19, 19, 19, 19, 19, 19, 23, 23, 23, 23, 23, 23, 23, 27, 27, 27, 27, 27,
            27, 32, 32, 32, 32, 32, 37, 37, 37, 37, 37, 37, 37, 37, 37, 37,
        ],
    ];

    let u16_at = |i: usize| data.get(i..i + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let (w, h, nc) = (u16_at(0)? as usize, u16_at(2)? as usize, u16_at(4)?);
    if nc != 3 || w == 0 || h == 0 || w > 8192 || h > 8192 || w.saturating_mul(h) > 8_000_000
        || w.div_ceil(8) * h.div_ceil(8) > data.len() * 2
    {
        return None;
    }
    let mut q = [[0f32; 64]; 2];
    for (t, qt) in q.iter_mut().enumerate() {
        let source = data.get(6 + 64 * t..6 + 64 * (t + 1))?;
        for i in 0..64 {
            qt[ZIGZAG[i]] = source[i] as f32;
        }
    }
    let lookup = |table: &([u8; 16], &[u8])| -> HashMap<(u8, u16), u8> {
        let mut map = HashMap::new();
        let mut code = 0u16;
        let mut index = 0usize;
        for (length, &count) in table.0.iter().enumerate() {
            for _ in 0..count {
                map.insert((length as u8 + 1, code), table.1[index]);
                code = code.wrapping_add(1);
                index += 1;
            }
            code <<= 1;
        }
        map
    };
    let (dcl, dcc, acl, acc) = (lookup(&DC_L), lookup(&DC_C), lookup(&AC_L), lookup(&AC_C));
    let (bw, bh) = (w.div_ceil(8), h.div_ceil(8));
    let mut planes = vec![[0f32; 3]; bw * 8 * bh * 8];
    let mut pos = 134;
    for by in 0..bh {
        let mut n = u16_at(pos)? as usize;
        pos += 2;
        if n & 0x8000 != 0 {
            n = ((n & 0x7fff) << 16) | u16_at(pos)? as usize;
            pos += 2;
        }
        let raw = data.get(pos..pos + n)?;
        pos += n;
        let mut bytes = Vec::with_capacity(n);
        let mut i = 0;
        while i < raw.len() {
            bytes.push(raw[i]);
            i += if raw[i] == 0xff && raw.get(i + 1) == Some(&0) { 2 } else { 1 };
        }
        let mut reader = BitReader { bytes: &bytes, bit: 0 };
        let mut predictor = [0i32; 3];
        for bx in 0..bw {
            for channel in 0..3 {
                let (dc, ac) = if channel == 0 { (&dcl, &acl) } else { (&dcc, &acc) };
                let extend = |value: u32, size: u8| {
                    if size == 0 {
                        0
                    } else if value >= 1 << (size - 1) {
                        value as i32
                    } else {
                        value as i32 - (1 << size) + 1
                    }
                };
                let mut coef = [0f32; 64];
                let size = reader.huffman(dc)?;
                let value = reader.read(size)?;
                predictor[channel] += extend(value, size);
                coef[0] = predictor[channel] as f32;
                let mut k = 1;
                while k < 64 {
                    let rs = reader.huffman(ac)?;
                    let (run, size) = ((rs >> 4) as usize, rs & 15);
                    if size == 0 {
                        if run == 15 {
                            k += 16;
                            continue;
                        }
                        break;
                    }
                    k += run;
                    if k > 63 {
                        return None;
                    }
                    let value = reader.read(size)?;
                    coef[ZIGZAG[k]] = extend(value, size) as f32;
                    k += 1;
                }
                let quant = &q[(channel > 0) as usize];
                let block: [f32; 64] = std::array::from_fn(|i| coef[i] * quant[i]);
                let image = idct(&block);
                for y in 0..8 {
                    for x in 0..8 {
                        planes[(by * 8 + y) * bw * 8 + bx * 8 + x][channel] =
                            image[y * 8 + x] + if channel == 0 { 128.0 } else { 0.0 };
                    }
                }
            }
        }
    }
    let mut rgb = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            let [luma, cb, cr] = planes[y * bw * 8 + x];
            for value in [luma + 1.402 * cr, luma - 0.344_136 * cb - 0.714_136 * cr, luma + 1.772 * cb] {
                rgb.push(value.round().clamp(0.0, 255.0) as u8);
            }
        }
    }
    Some((w as u32, h as u32, rgb))
}

struct BitReader<'a> {
    bytes: &'a [u8],
    bit: usize,
}

impl BitReader<'_> {
    fn read(&mut self, len: u8) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..len {
            let byte = *self.bytes.get(self.bit >> 3)?;
            value = (value << 1) | u32::from((byte >> (7 - (self.bit & 7))) & 1);
            self.bit += 1;
        }
        Some(value)
    }

    fn huffman(&mut self, table: &HashMap<(u8, u16), u8>) -> Option<u8> {
        let mut code = 0u16;
        for length in 1..=16u8 {
            code = (code << 1) | self.read(1)? as u16;
            if let Some(value) = table.get(&(length, code)) {
                return Some(*value);
            }
        }
        None
    }
}

fn idct(block: &[f32; 64]) -> [f32; 64] {
    let basis = |u: usize, x: usize| {
        let scale = if u == 0 { std::f32::consts::FRAC_1_SQRT_2 } else { 1.0 };
        scale * (((2 * x + 1) * u) as f32 * std::f32::consts::PI / 16.0).cos()
    };
    let mut temp = [0f32; 64];
    for v in 0..8 {
        for x in 0..8 {
            temp[v * 8 + x] = (0..8).map(|u| block[v * 8 + u] * basis(u, x)).sum::<f32>() / 2.0;
        }
    }
    let mut out = [0f32; 64];
    for y in 0..8 {
        for x in 0..8 {
            out[y * 8 + x] = (0..8).map(|v| temp[v * 8 + x] * basis(v, y)).sum::<f32>() / 2.0;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// SAI 1: libsai's virtual block file system, thumbnail pseudo-file only.
// ---------------------------------------------------------------------------

const PAGE: usize = 4096;
const BM32: u32 = 0x3233_4D42;

struct SaiReader {
    file: File,
    pages: u32,
    table: Option<(u32, [u8; PAGE])>,
}

struct FatEntry {
    name: String,
    kind: u8,
    page: u32,
    size: u32,
}

impl SaiReader {
    fn open(path: &Path) -> Option<Self> {
        let file = File::open(path).ok()?;
        let length = file.metadata().ok()?.len();
        if length < (3 * PAGE) as u64 {
            return None;
        }
        Some(Self { file, pages: (length / PAGE as u64) as u32, table: None })
    }

    fn raw_page(&mut self, index: u32) -> Option<[u8; PAGE]> {
        if index >= self.pages {
            return None;
        }
        self.file.seek(SeekFrom::Start(u64::from(index) * PAGE as u64)).ok()?;
        let mut page = [0u8; PAGE];
        self.file.read_exact(&mut page).ok()?;
        Some(page)
    }

    fn table_page(&mut self, index: u32) -> Option<[u8; PAGE]> {
        if let Some((cached, page)) = self.table {
            if cached == index {
                return Some(page);
            }
        }
        let mut page = self.raw_page(index)?;
        decrypt_table(&mut page, index);
        self.table = Some((index, page));
        Some(page)
    }

    fn page(&mut self, index: u32) -> Option<[u8; PAGE]> {
        if index % 512 == 0 {
            return self.table_page(index);
        }
        let table = self.table_page(index - index % 512)?;
        let slot = (index % 512) as usize * 8;
        let checksum = u32::from_le_bytes(table[slot..slot + 4].try_into().ok()?);
        let mut page = self.raw_page(index)?;
        decrypt_data(&mut page, checksum);
        (page_checksum(&page) == checksum).then_some(page)
    }

    fn fat(&mut self) -> Option<Vec<FatEntry>> {
        self.fat_at(2)
    }

    fn fat_at(&mut self, page_index: u32) -> Option<Vec<FatEntry>> {
        let root = self.page(page_index)?;
        let mut entries = Vec::new();
        for i in 0..64 {
            let base = i * 64;
            let flags = u32::from_le_bytes(root.get(base..base + 4)?.try_into().ok()?);
            if flags == 0 {
                break;
            }
            let name_bytes = root.get(base + 4..base + 36)?;
            let name = String::from_utf8_lossy(&name_bytes[..name_bytes.iter().position(|b| *b == 0).unwrap_or(32)]).to_string();
            let kind = root[base + 38];
            let page = u32::from_le_bytes(root.get(base + 40..base + 44)?.try_into().ok()?);
            let size = u32::from_le_bytes(root.get(base + 44..base + 48)?.try_into().ok()?);
            entries.push(FatEntry { name, kind, page, size });
        }
        Some(entries)
    }

    fn read_entry(&mut self, entry: &FatEntry) -> Option<Vec<u8>> {
        if entry.size == 0 || entry.size > (1 << 30) || entry.page == 0 {
            return None;
        }
        let mut out = Vec::with_capacity(entry.size as usize);
        let mut page_index = entry.page;
        while out.len() < entry.size as usize {
            let data = self.page(page_index)?;
            let take = (entry.size as usize - out.len()).min(PAGE);
            out.extend_from_slice(&data[..take]);
            if out.len() >= entry.size as usize {
                break;
            }
            let table = self.page(page_index - page_index % 512)?;
            let slot = (page_index % 512) as usize * 8;
            let next = u32::from_le_bytes(table.get(slot + 4..slot + 8)?.try_into().ok()?);
            if next == 0 {
                break;
            }
            page_index = next;
        }
        (out.len() == entry.size as usize).then_some(out)
    }
}

fn decrypt_table(page: &mut [u8; PAGE], page_index: u32) {
    let mut previous = page_index & !511;
    for chunk in page.chunks_exact_mut(4) {
        let current = u32::from_le_bytes(chunk.try_into().unwrap());
        let value = previous ^ current ^ key_sum(previous);
        chunk.copy_from_slice(&value.rotate_left(16).to_le_bytes());
        previous = current;
    }
}

fn decrypt_data(page: &mut [u8; PAGE], checksum: u32) {
    let mut previous = checksum;
    for chunk in page.chunks_exact_mut(4) {
        let current = u32::from_le_bytes(chunk.try_into().unwrap());
        let value = current.wrapping_sub(previous ^ key_sum(previous));
        chunk.copy_from_slice(&value.to_le_bytes());
        previous = current;
    }
}

fn key_sum(value: u32) -> u32 {
    let key = &sai_key::USER_KEY;
    key[(value >> 24) as usize & 0xff]
        .wrapping_add(key[(value >> 16) as usize & 0xff])
        .wrapping_add(key[(value >> 8) as usize & 0xff])
        .wrapping_add(key[value as usize & 0xff])
}

fn page_checksum(page: &[u8; PAGE]) -> u32 {
    let mut sum = 0u32;
    for chunk in page.chunks_exact(4) {
        let value = u32::from_le_bytes(chunk.try_into().unwrap());
        sum = sum.wrapping_mul(2) | (sum >> 31);
        sum ^= value;
    }
    sum | 1
}

fn sai1_preview(path: &Path) -> Option<Rgba> {
    // SAI 2 can also write files with the .sai extension; prefer its container.
    let mut probe = File::open(path).ok()?;
    let mut magic = [0u8; 16];
    if probe.read_exact(&mut magic).is_ok() && &magic == b"SAI-CANVAS-TYPE0" {
        return sai2_preview(path);
    }
    let mut reader = SaiReader::open(path)?;
    let thumbnail = reader.fat()?.into_iter().find(|entry| entry.name.eq_ignore_ascii_case("thumbnail"))?;
    if thumbnail.kind != 0x80 {
        return None;
    }
    let data = reader.read_entry(&thumbnail)?;
    if data.len() < 12 {
        return None;
    }
    let width = u32::from_le_bytes(data[0..4].try_into().ok()?);
    let height = u32::from_le_bytes(data[4..8].try_into().ok()?);
    let tag = u32::from_le_bytes(data[8..12].try_into().ok()?);
    if tag != BM32 || width == 0 || height == 0 || width > 4096 || height > 4096 {
        return None;
    }
    let count = (width as usize).checked_mul(height as usize)?;
    let pixels = data.get(12..12 + count.checked_mul(4)?)?;
    // SAI stores its preview DIB as BGRA; this pipeline speaks RGBA.
    let mut rgba = pixels.to_vec();
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Some((width, height, rgba))
}

fn sai1_full(path: &Path) -> Option<Rgba> {
    // SAI 2 can also write files with the .sai extension.
    let mut probe = File::open(path).ok()?;
    let mut magic = [0u8; 16];
    if probe.read_exact(&mut magic).is_ok() && &magic == b"SAI-CANVAS-TYPE0" {
        return sai2_full(path);
    }
    let mut reader = SaiReader::open(path)?;
    let root = reader.fat()?;
    let canvas_entry = root.iter().find(|entry| entry.name.eq_ignore_ascii_case("canvas") && entry.kind == 0x80)?;
    let canvas = reader.read_entry(canvas_entry)?;
    if canvas.len() < 12 {
        return None;
    }
    let width = u32::from_le_bytes(canvas[4..8].try_into().ok()?);
    let height = u32::from_le_bytes(canvas[8..12].try_into().ok()?);
    if width == 0 || height == 0 || width > 100_000 || height > 100_000 || width as u64 * height as u64 > 40_000_000 {
        return None;
    }
    let table_entry = root.iter().find(|entry| entry.name.eq_ignore_ascii_case("laytbl") && entry.kind == 0x80)?;
    let table = reader.read_entry(table_entry)?;
    if table.len() < 4 {
        return None;
    }
    let count = u32::from_le_bytes(table[0..4].try_into().ok()?) as usize;
    if count == 0 || 4 + count * 8 > table.len() {
        return None;
    }
    let mut layers: Vec<(u32, u16)> = Vec::with_capacity(count);
    for chunk in table[4..4 + count * 8].chunks_exact(8) {
        layers.push((u32::from_le_bytes(chunk[0..4].try_into().ok()?), u16::from_le_bytes(chunk[4..6].try_into().ok()?)));
    }
    let layers_page = root.iter().find(|entry| entry.name.eq_ignore_ascii_case("layers") && entry.kind == 0x10).map(|entry| entry.page);
    let sublayers_page = root.iter().find(|entry| entry.name.eq_ignore_ascii_case("sublayers") && entry.kind == 0x10).map(|entry| entry.page);
    let mut canvas_rgba = vec![0u8; width as usize * height as usize * 4];
    // `laytbl` lists layers from top to bottom; painting goes bottom-up.
    for (identifier, kind) in layers.into_iter().rev() {
        if kind != 3 {
            continue;
        }
        let Some(entry) = find_sai1_layer(&mut reader, layers_page, identifier).or_else(|| find_sai1_layer(&mut reader, sublayers_page, identifier)) else {
            continue;
        };
        let Some(data) = reader.read_entry(&entry) else { continue };
        composite_sai1_layer(&mut canvas_rgba, width, height, &data);
    }
    Some((width, height, canvas_rgba))
}

fn find_sai1_layer(reader: &mut SaiReader, folder_page: Option<u32>, identifier: u32) -> Option<FatEntry> {
    let page = folder_page?;
    let expected = format!("{identifier:08x}");
    reader.fat_at(page)?.into_iter().find(|entry| entry.kind == 0x80 && entry.name.eq_ignore_ascii_case(&expected))
}

fn composite_sai1_layer(canvas: &mut [u8], canvas_width: u32, canvas_height: u32, data: &[u8]) {
    if data.len() < 37 || u32::from_le_bytes(data[0..4].try_into().unwrap()) != 3 {
        return;
    }
    let layer_width = u32::from_le_bytes(data[16..20].try_into().unwrap());
    let layer_height = u32::from_le_bytes(data[20..24].try_into().unwrap());
    let x = i32::from_le_bytes(data[8..12].try_into().unwrap());
    let y = i32::from_le_bytes(data[12..16].try_into().unwrap());
    // SAI 1 把图层不透明度存成 0–100 的百分比（100 = 完全不透明）。
    let opacity = ((data[28] as u32) * 255 / 100).min(255);
    let visible = data[29] != 0;
    if !visible || layer_width == 0 || layer_height == 0 || layer_width > 100_000 || layer_height > 100_000
        || layer_width as u64 * layer_height as u64 > (1 << 27)
    {
        return;
    }
    // 混合模式是四字符标记，文件里按相反顺序存放（"norm" 存成 "mron"）。
    let blending = data[33..37].try_into().map(u32::from_be_bytes).unwrap_or(u32::from_le_bytes(*b"norm"));
    let tiles_x = (layer_width / 32) as usize;
    let tiles_y = (layer_height / 32) as usize;
    if tiles_x == 0 || tiles_y == 0 {
        return;
    }
    let mut offset = 37;
    while offset + 4 <= data.len() {
        let tag = u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap());
        if tag == 0 {
            offset += 4;
            break;
        }
        if offset + 8 > data.len() {
            break;
        }
        let length = u32::from_le_bytes(data[offset + 4..offset + 8].try_into().unwrap()) as usize;
        offset += 8 + length.min(data.len());
    }
    let Some(tile_map) = data.get(offset..offset + tiles_x * tiles_y) else { return };
    offset += tiles_x * tiles_y;
    let mut layer = vec![0u8; layer_width as usize * layer_height as usize * 4];
    for tile_y in 0..tiles_y {
        for tile_x in 0..tiles_x {
            if tile_map[tile_y * tiles_x + tile_x] == 0 {
                continue;
            }
            let mut tile = [0u8; 0x1000];
            for channel in 0..4 {
                let Some(size_bytes) = data.get(offset..offset + 2) else { return };
                offset += 2;
                let size = u16::from_le_bytes(size_bytes.try_into().unwrap()) as usize;
                let Some(body) = data.get(offset..offset + size) else { return };
                offset += size;
                rle_tile_channel(body, &mut tile, channel);
            }
            // SAI stores four more channels (usually masks) after RGBA.
            for _ in 0..4 {
                let Some(size_bytes) = data.get(offset..offset + 2) else { return };
                offset += 2;
                let size = u16::from_le_bytes(size_bytes.try_into().unwrap()) as usize;
                offset = offset.saturating_add(size);
            }
            let origin_x = tile_x * 32;
            let origin_y = tile_y * 32;
            for row in 0..32 {
                let source_row = row * 32 * 4;
                let target_row = (origin_y + row) as usize * layer_width as usize * 4;
                for column in 0..32 {
                    let source = source_row + column * 4;
                    let target = target_row + (origin_x + column) as usize * 4;
                    layer[target..target + 4].copy_from_slice(&tile[source..source + 4]);
                }
            }
        }
    }
    let left = x.max(0) as usize;
    let top = y.max(0) as usize;
    let right = (x + layer_width as i32).min(canvas_width as i32).max(0) as usize;
    let bottom = (y + layer_height as i32).min(canvas_height as i32).max(0) as usize;
    if left >= right || top >= bottom {
        return;
    }
    let source_x = (left as i32 - x).max(0) as usize;
    let source_y = (top as i32 - y).max(0) as usize;
    for ty in top..bottom {
        for tx in left..right {
            let sx = source_x + tx - left;
            let sy = source_y + ty - top;
            if sx >= layer_width as usize || sy >= layer_height as usize {
                continue;
            }
            let source = (sy * layer_width as usize + sx) * 4;
            let target = (ty as usize * canvas_width as usize + tx) * 4;
            composite_sai1_pixel(&mut canvas[target..target + 4], &layer[source..source + 4], opacity, blending);
        }
    }
}

fn rle_tile_channel(source: &[u8], tile: &mut [u8; 0x1000], channel: usize) {
    let mut input = 0usize;
    let mut written = 0usize;
    while written < 1024 && input < source.len() {
        let length = source[input] as usize;
        input += 1;
        match length {
            128 => {}
            0..=127 => {
                let count = length + 1;
                for _ in 0..count {
                    if written >= 1024 || input >= source.len() { return; }
                    tile[written * 4 + channel] = source[input];
                    input += 1;
                    written += 1;
                }
            }
            _ => {
                let count = (length ^ 0xFF) + 2;
                if input >= source.len() { return; }
                let value = source[input];
                input += 1;
                for _ in 0..count {
                    if written >= 1024 { return; }
                    tile[written * 4 + channel] = value;
                    written += 1;
                }
            }
        }
    }
}

fn composite_sai1_pixel(target: &mut [u8], source: &[u8], opacity: u32, blending: u32) {
    let source_alpha = source[3] as u32;
    if source_alpha == 0 {
        return;
    }
    let alpha = (source_alpha * opacity / 255) as u8;
    if alpha == 0 {
        return;
    }
    let source_rgb = [
        (source[2] as u32 * 255).saturating_div(source_alpha).min(255) as u8,
        (source[1] as u32 * 255).saturating_div(source_alpha).min(255) as u8,
        (source[0] as u32 * 255).saturating_div(source_alpha).min(255) as u8,
    ];
    let base_rgb = [target[0], target[1], target[2]];
    let base_alpha = target[3] as u32;
    let blended = [
        blend_channel(blending, base_rgb[0], source_rgb[0]),
        blend_channel(blending, base_rgb[1], source_rgb[1]),
        blend_channel(blending, base_rgb[2], source_rgb[2]),
    ];
    let src_factor = alpha as u32;
    let dst_factor = base_alpha * (255 - src_factor) / 255;
    let out_alpha = src_factor + dst_factor;
    if out_alpha == 0 {
        target.fill(0);
        return;
    }
    for channel in 0..3 {
        target[channel] = ((blended[channel] as u32 * src_factor
            + base_rgb[channel] as u32 * dst_factor)
            / out_alpha)
            .min(255) as u8;
    }
    target[3] = out_alpha.min(255) as u8;
}

fn blend_channel(mode: u32, base: u8, source: u8) -> u8 {
    let b = base as u32;
    let s = source as u32;
    let value = match mode {
        m if m == u32::from_le_bytes(*b"mul ") => b * s / 255,
        m if m == u32::from_le_bytes(*b"scrn") => 255 - (255 - b) * (255 - s) / 255,
        m if m == u32::from_le_bytes(*b"over") => {
            if b < 128 { 2 * b * s / 255 } else { 255 - 2 * (255 - b) * (255 - s) / 255 }
        }
        m if m == u32::from_le_bytes(*b"add ") => (b + s).min(255),
        m if m == u32::from_le_bytes(*b"sub ") => b.saturating_sub(s),
        m if m == u32::from_le_bytes(*b"adsb") => b.saturating_sub(s),
        _ => s,
    };
    value.min(255) as u8
}

// ---------------------------------------------------------------------------
// 共享的图片解码与缩放。
// ---------------------------------------------------------------------------

/// 解码任意 `image` 能识别的字节（PNG/JPG 都走这里），统一成直通 alpha 的 RGBA。
fn img_rgba(bytes: &[u8]) -> Option<Rgba> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    // 画稿的整页图层 / 合并图也可能是几千万像素，别被默认 512MiB 分配上限拦下
    reader.no_limits();
    let image = reader.decode().ok()?.to_rgba8();
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height, image.into_raw()))
}

fn shrink(image: Rgba, max: u32) -> Rgba {
    use rayon::prelude::*;
    let (width, height, pixels) = image;
    if width == 0 || height == 0 || width.max(height) <= max {
        return (width, height, pixels);
    }
    let scale = width.max(height) as f64 / max as f64;
    let (tw, th) = (
        ((width as f64 / scale).round() as u32).max(1),
        ((height as f64 / scale).round() as u32).max(1),
    );
    let mut out = vec![0u8; (tw * th * 4) as usize];
    if pixels.len() < (width as usize) * (height as usize) * 4 {
        return (width, height, pixels);
    }
    let wu = width as usize;
    out.par_chunks_mut((tw * 4) as usize)
        .enumerate()
        .for_each(|(ty, row)| {
            let tyu = ty as u32;
            let y0 = (tyu as f64 * scale) as u32;
            let y1 = (((tyu + 1) as f64 * scale) as u32)
                .clamp(tyu + 1, height)
                .min(height);
            for tx in 0..tw as usize {
                let txu = tx as u32;
                let x0 = (txu as f64 * scale) as u32;
                let x1 = (((txu + 1) as f64 * scale) as u32)
                    .clamp(txu + 1, width)
                    .min(width);
                let mut acc = [0u32; 4];
                let mut count = 0u32;
                for y in y0..y1 {
                    let mut p = (y as usize * wu + x0 as usize) * 4;
                    for _ in x0..x1 {
                        let alpha = pixels[p + 3] as u32;
                        acc[0] += pixels[p] as u32 * alpha;
                        acc[1] += pixels[p + 1] as u32 * alpha;
                        acc[2] += pixels[p + 2] as u32 * alpha;
                        acc[3] += alpha;
                        count += 1;
                        p += 4;
                    }
                }
                let target = &mut row[tx * 4..tx * 4 + 4];
                let a_sum = acc[3];
                for c in 0..3 {
                    target[c] = if a_sum > 0 { (acc[c] / a_sum) as u8 } else { 0 };
                }
                target[3] = (acc[3] / count.max(1)) as u8;
            }
        });
    (tw, th, out)
}

fn read_be_u32(file: &mut File) -> Option<u32> {
    let mut bytes = [0u8; 4];
    file.read_exact(&mut bytes).ok()?;
    Some(u32::from_be_bytes(bytes))
}

fn read_be_u16(file: &mut File) -> Option<u16> {
    let mut bytes = [0u8; 2];
    file.read_exact(&mut bytes).ok()?;
    Some(u16::from_be_bytes(bytes))
}

fn read_be_u8(file: &mut File) -> Option<u8> {
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte).ok()?;
    Some(byte[0])
}

