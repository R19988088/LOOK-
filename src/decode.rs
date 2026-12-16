//! 解码流水线：整页池与缩略图池分开，整页永远优先。
//!
//! 一张 7016×4961 的 TIFF 解出来就是 100 MB 上下的中间缓冲，几千万像素的图
//! 同时开五个线程会直接把机器按住。所以这里的取舍是：
//! - 整页只预取「当前 / 下一组 / 上一页」，缩略图只在抽屉真拉开时排；
//! - 整页纹理超过 `FULL_MAX_SIDE` 先在解码线程里缩好，主线程不再上传几百 MB；
//! - 缩略图只有 256px，解完落磁盘缓存，第二次打开直接读小图；
//! - 整页在解的时候，缩略图线程先让一让，别和整页抢内存带宽。

use crate::book::{decode_bytes, Book, BookKind, Reader};
use crossbeam_channel::{unbounded, Receiver, Sender};
use image::DynamicImage;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// 整页纹理的长边上限：画面永远按窗口 fit 显示，再大只是白烧显存和上传带宽
pub const FULL_MAX_SIDE: u32 = 2560;
/// 缩略图宽度
pub const THUMB_W: u32 = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Full,
    Thumb,
}

pub struct Decoded {
    pub idx: usize,
    pub kind: Kind,
    pub size: [u32; 2],
    pub rgba: Vec<u8>,
    pub generation: u64,
    pub book_id: u64,
    /// 解码失败：不占着「载入中…」，也不让 UI 每帧重复排同一个任务
    pub failed: bool,
}

struct Job {
    idx: usize,
    book: Arc<Book>,
    generation: u64,
    book_id: u64,
    /// false = 后台预生成磁盘缓存，不往 UI 送纹理；true = 抽屉里看得见、需要立刻显示的缩略图
    deliver: bool,
}

/// 整页任务计数（排队 + 解码中）：缩略图线程据此让路，别和整页抢内存带宽。
struct PendingGuard<'a>(&'a AtomicU32);
impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct Decoder {
    full_tx: Sender<Job>,
    thumb_tx: Sender<Job>,
    thumb_bg_tx: Sender<Job>,
    done_rx: Receiver<Decoded>,
    full_inflight: HashSet<usize>,
    thumb_inflight: HashSet<usize>,
    generation: Arc<AtomicU64>,
    book_id: Arc<AtomicU64>,
    full_pending: Arc<AtomicU32>,
}

impl Decoder {
    pub fn new() -> Self {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        // 整页最多两条：一条在解当前页，另一条预取下一页，已经够翻页不等人了
        let full_threads = cores.saturating_sub(1).clamp(1, 2);

        let (full_tx, full_rx) = unbounded::<Job>();
        let (thumb_tx, thumb_rx) = unbounded::<Job>();
        let (thumb_bg_tx, thumb_bg_rx) = unbounded::<Job>();
        let (done_tx, done_rx) = unbounded::<Decoded>();
        let generation = Arc::new(AtomicU64::new(0));
        let book_id = Arc::new(AtomicU64::new(0));
        let full_active = Arc::new(AtomicU32::new(0));
        let full_pending = Arc::new(AtomicU32::new(0));

        for i in 0..full_threads {
            let rx: Receiver<Job> = full_rx.clone();
            let done_tx = done_tx.clone();
            let generation = generation.clone();
            let current_book = book_id.clone();
            let full_active = full_active.clone();
            let full_pending = full_pending.clone();
            std::thread::Builder::new()
                .name(format!("decode-full-{i}"))
                .spawn(move || {
                    full_worker(
                        rx,
                        done_tx,
                        generation,
                        current_book,
                        full_active,
                        full_pending,
                    )
                })
                .ok();
        }

        {
            let rx: Receiver<Job> = thumb_rx.clone();
            let bg_rx: Receiver<Job> = thumb_bg_rx.clone();
            let done_tx = done_tx.clone();
            let generation = generation.clone();
            let current_book = book_id.clone();
            let full_active = full_active.clone();
            let full_pending = full_pending.clone();
            std::thread::Builder::new()
                .name("decode-thumb".into())
                .spawn(move || {
                    thumb_worker(
                        rx,
                        bg_rx,
                        done_tx,
                        generation,
                        current_book,
                        full_active,
                        full_pending,
                    )
                })
                .ok();
        }

        Self {
            full_tx,
            thumb_tx,
            thumb_bg_tx,
            done_rx,
            full_inflight: HashSet::new(),
            thumb_inflight: HashSet::new(),
            generation,
            book_id,
            full_pending,
        }
    }

    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// 还有缩略图任务在解（UI 据此决定要不要定时刷帧取结果）
    pub fn thumb_busy(&self) -> bool {
        !self.thumb_inflight.is_empty()
    }

    /// 翻页时调用：让所有在途整页任务失效。
    pub fn bump(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.full_inflight.clear();
    }

    /// 换书时调用：作废所有任务（含缩略图）。
    pub fn new_book(&mut self) -> u64 {
        let id = self.book_id.fetch_add(1, Ordering::AcqRel) + 1;
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.full_inflight.clear();
        self.thumb_inflight.clear();
        id
    }

    pub fn request_full(&mut self, book: &Arc<Book>, idx: usize, book_id: u64) {
        if !self.full_inflight.insert(idx) {
            return;
        }
        self.full_pending.fetch_add(1, Ordering::AcqRel);
        if self
            .full_tx
            .send(Job {
                idx,
                book: book.clone(),
                generation: self.current_generation(),
                book_id,
                deliver: true,
            })
            .is_err()
        {
            self.full_pending.fetch_sub(1, Ordering::AcqRel);
            self.full_inflight.remove(&idx);
        }
    }

    pub fn request_thumb(&mut self, book: &Arc<Book>, idx: usize, book_id: u64) {
        if !self.thumb_inflight.insert(idx) {
            return;
        }
        if self
            .thumb_tx
            .send(Job {
                idx,
                book: book.clone(),
                generation: self.current_generation(),
                book_id,
                deliver: true,
            })
            .is_err()
        {
            self.thumb_inflight.remove(&idx);
        }
    }

    /// 后台把整本书的缩略图逐张解好写进磁盘缓存（低优先级，让路给整页解码）。
    /// 从当前页向两边扩散排队，用户附近几页最先有；抽屉打开时直接从缓存读小图。
    pub fn prefetch_thumbs(&mut self, book: &Arc<Book>, current: usize, book_id: u64) {
        let n = book.len();
        if n == 0 {
            return;
        }
        let cur = current.min(n - 1);
        let generation = self.current_generation();
        let mut d = 0usize;
        loop {
            let mut any = false;
            if cur + d < n {
                any = true;
                if self
                    .thumb_bg_tx
                    .send(Job {
                        idx: cur + d,
                        book: book.clone(),
                        generation,
                        book_id,
                        deliver: false,
                    })
                    .is_err()
                {
                    return;
                }
            }
            if d > 0 && d <= cur {
                any = true;
                if self
                    .thumb_bg_tx
                    .send(Job {
                        idx: cur - d,
                        book: book.clone(),
                        generation,
                        book_id,
                        deliver: false,
                    })
                    .is_err()
                {
                    return;
                }
            }
            if !any {
                break;
            }
            d += 1;
        }
    }

    /// 取走所有已完成结果（主线程每帧调用一次）。
    pub fn drain(&mut self) -> Vec<Decoded> {
        let mut v = Vec::new();
        while let Ok(d) = self.done_rx.try_recv() {
            match d.kind {
                Kind::Full => {
                    self.full_inflight.remove(&d.idx);
                }
                Kind::Thumb => {
                    self.thumb_inflight.remove(&d.idx);
                }
            }
            v.push(d);
        }
        v
    }
}

/// 整页：解完在 worker 里先缩到长边 2560，主线程只贴着窗口显示，用不到原尺寸。
fn full_worker(
    rx: Receiver<Job>,
    done: Sender<Decoded>,
    generation: Arc<AtomicU64>,
    current_book: Arc<AtomicU64>,
    full_active: Arc<AtomicU32>,
    full_pending: Arc<AtomicU32>,
) {
    let mut reader: Option<Reader> = None;
    let mut reader_path: Option<PathBuf> = None;
    while let Ok(job) = rx.recv() {
        // 无论过期与否都记着把排队计数还掉
        let _pending = PendingGuard(&full_pending);
        if job.book_id != current_book.load(Ordering::Acquire) {
            continue; // 换书了
        }
        if job.generation < generation.load(Ordering::Acquire) {
            continue; // 用户已经翻走，丢掉过期整页任务
        }
        prepare_reader(&job.book, &mut reader, &mut reader_path);

        full_active.fetch_add(1, Ordering::AcqRel);
        let t0 = std::time::Instant::now();
        crate::trace(&format!("worker: begin decode idx={}", job.idx));
        let img = decode_page(&job.book, &mut reader, job.idx);
        crate::trace(&format!(
            "worker: decoded idx={} ok={} took {:?}",
            job.idx,
            img.is_some(),
            t0.elapsed()
        ));
        full_active.fetch_sub(1, Ordering::AcqRel);

        let Some(img) = img else {
            // 解不开也要回个信，否则 UI 永远停在「载入中…」并反复重排这一页
            if job.generation >= generation.load(Ordering::Acquire)
                && job.book_id == current_book.load(Ordering::Acquire)
            {
                let _ = done.send(Decoded {
                    idx: job.idx,
                    kind: Kind::Full,
                    size: [0, 0],
                    rgba: Vec::new(),
                    generation: job.generation,
                    book_id: job.book_id,
                    failed: true,
                });
            }
            continue;
        };
        // 解的时候用户又翻走了：别再往主线程送一张没人要的大图
        if job.generation < generation.load(Ordering::Acquire)
            || job.book_id != current_book.load(Ordering::Acquire)
        {
            continue;
        }
        let t1 = std::time::Instant::now();
        let (size, rgba) = full_rgba(img);
        crate::trace(&format!(
            "worker: full_rgba idx={} size={:?} took {:?}",
            job.idx,
            size,
            t1.elapsed()
        ));
        let _ = done.send(Decoded {
            idx: job.idx,
            kind: Kind::Full,
            size,
            rgba,
            generation: job.generation,
            book_id: job.book_id,
            failed: false,
        });
    }
}

/// 缩略图：单线程，高优先级队列（抽屉里看得见的）始终排在后台预生成之前；
/// 整页在排队/解码时后台预生成先让路。
fn thumb_worker(
    rx: Receiver<Job>,
    bg_rx: Receiver<Job>,
    done: Sender<Decoded>,
    generation: Arc<AtomicU64>,
    current_book: Arc<AtomicU64>,
    full_active: Arc<AtomicU32>,
    full_pending: Arc<AtomicU32>,
) {
    let mut reader: Option<Reader> = None;
    let mut reader_path: Option<PathBuf> = None;
    // 后台任务等整页让路时如果抽屉来了高优先级请求，先把它挂在这里去处理高优先级
    let mut deferred_bg: Option<Job> = None;
    loop {
        // 先清高优先级队列；空下来才从后台队列取
        let job = match rx.try_recv() {
            Ok(j) => j,
            Err(crossbeam_channel::TryRecvError::Disconnected) => break,
            Err(crossbeam_channel::TryRecvError::Empty) => {
                if let Some(j) = deferred_bg.take() {
                    j
                } else {
                    crossbeam_channel::select! {
                        recv(rx) -> msg => match msg {
                            Ok(j) => j,
                            Err(_) => break,
                        },
                        recv(bg_rx) -> msg => match msg {
                            Ok(j) => j,
                            Err(_) => break,
                        },
                    }
                }
            }
        };
        if job.book_id != current_book.load(Ordering::Acquire) {
            continue;
        }
        if !job.deliver {
            // 后台预生成：已有磁盘缓存就跳过，不占 UI 显存
            let Some(p) = thumb_cache_path(&job.book, job.idx) else {
                continue;
            };
            if p.exists() {
                continue;
            }
            // 整页正在排队或解码：先让路，别去抢内存带宽；
            // 期间抽屉如果来了看得见的缩略图请求，立刻挂起后台任务先去处理它
            let mut job_opt = Some(job);
            loop {
                if job_opt
                    .as_ref()
                    .map(|j| j.book_id != current_book.load(Ordering::Acquire))
                    .unwrap_or(true)
                {
                    job_opt = None;
                    break;
                }
                if full_active.load(Ordering::Acquire) == 0
                    && full_pending.load(Ordering::Acquire) == 0
                {
                    break;
                }
                if !rx.is_empty() {
                    deferred_bg = job_opt.take();
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let Some(job) = job_opt else {
                continue;
            };
            prepare_reader(&job.book, &mut reader, &mut reader_path);
            if let Some(img) = decode_thumb_page(&job.book, &mut reader, job.idx) {
                let (size, rgba) = thumb_rgba(img);
                save_thumb(&job.book, job.idx, size, &rgba);
            }
            continue;
        }
        if let Some((size, rgba)) = load_thumb(&job.book, job.idx) {
            let _ = done.send(Decoded {
                idx: job.idx,
                kind: Kind::Thumb,
                size,
                rgba,
                generation: job.generation,
                book_id: job.book_id,
                failed: false,
            });
            continue;
        }
        // 整页正在解：等它一会儿，别同时开两三张几千万像素的图把内存打满
        let mut waited = 0u32;
        while full_active.load(Ordering::Acquire) > 0 && waited < 60 {
            std::thread::sleep(Duration::from_millis(5));
            waited += 5;
        }
        if job.book_id != current_book.load(Ordering::Acquire) {
            continue;
        }
        prepare_reader(&job.book, &mut reader, &mut reader_path);
        let Some(img) = decode_thumb_page(&job.book, &mut reader, job.idx) else {
            let _ = done.send(Decoded {
                idx: job.idx,
                kind: Kind::Thumb,
                size: [0, 0],
                rgba: Vec::new(),
                generation: job.generation,
                book_id: job.book_id,
                failed: true,
            });
            continue;
        };
        let (size, rgba) = thumb_rgba(img);
        save_thumb(&job.book, job.idx, size, &rgba);
        let _ = done.send(Decoded {
            idx: job.idx,
            kind: Kind::Thumb,
            size,
            rgba,
            generation: generation.load(Ordering::Acquire),
            book_id: job.book_id,
            failed: false,
        });
    }
}

/// 文件夹里的图直接从路径解，省掉「先读整份文件到内存」那一份（几百 MB 的 TIFF 很吃这个）；
/// 压缩包 / 7z 还是走 Reader 取条目字节。
fn prepare_reader(book: &Book, reader: &mut Option<Reader>, reader_path: &mut Option<PathBuf>) {
    if book.kind == BookKind::Dir {
        *reader = None;
        *reader_path = None;
        return;
    }
    if reader_path.as_ref() != Some(&book.path) || reader.is_none() {
        *reader = Reader::open(book).ok();
        *reader_path = Some(book.path.clone());
    }
}

fn decode_page(book: &Book, reader: &mut Option<Reader>, idx: usize) -> Option<DynamicImage> {
    match book.kind {
        BookKind::Dir => {
            let p = book.pages.get(idx)?;
            if crate::paint::is_paint_ext(&page_ext(p)) {
                return paint_full(Path::new(p));
            }
            if page_ext(p) == "psd" {
                // image 0.25 不支持 PSD，走自带的合成图解码器（只读文件尾部合成数据）
                return crate::psd::decode_file(Path::new(p))
                    .map(image::DynamicImage::ImageRgba8);
            }
            let mut r = image::ImageReader::open(Path::new(p))
                .ok()?
                .with_guessed_format()
                .ok()?;
            // image 默认只允许 512MiB 分配：14000×9900 的 TIFF 光像素就 400MB+，
            // 加上 strip 缓冲直接报 Memory limit exceeded，页面永远打不开
            r.no_limits();
            r.decode().ok()
        }
        _ => {
            if crate::paint::is_paint_ext(&page_ext(book.pages.get(idx)?)) {
                let raw = reader.as_mut()?.read(idx).ok()?;
                return paint_full_bytes(&raw.bytes, &page_ext(book.pages.get(idx)?));
            }
            let r = reader.as_mut()?;
            let raw = r.read(idx).ok()?;
            decode_bytes(&raw.bytes)
                .ok()
                .map(image::DynamicImage::ImageRgba8)
        }
    }
}

fn page_ext(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn rgba_image(width: u32, height: u32, data: Vec<u8>) -> Option<DynamicImage> {
    image::RgbaImage::from_raw(width, height, data).map(DynamicImage::ImageRgba8)
}

fn paint_full(path: &Path) -> Option<DynamicImage> {
    let (width, height, data) = crate::paint::full_image(path)?;
    rgba_image(width, height, data)
}

/// 压缩包里的画稿：解码器只吃路径，落到临时文件再读，读完立刻删。
fn paint_full_bytes(bytes: &[u8], ext: &str) -> Option<DynamicImage> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!("picplus-paint-{}-{}.{}", std::process::id(), seq, ext);
    let tmp = std::env::temp_dir().join(name);
    std::fs::write(&tmp, bytes).ok()?;
    let out = paint_full(&tmp);
    let _ = std::fs::remove_file(&tmp);
    out
}

/// 画稿的缩略图直接用文件里自带的预览块，不解整张画布。
fn paint_thumb(path: &Path) -> Option<DynamicImage> {
    let (width, height, data) = crate::paint::thumbnail(path, THUMB_W)?;
    rgba_image(width, height, data)
}

fn decode_thumb_page(book: &Book, reader: &mut Option<Reader>, idx: usize) -> Option<DynamicImage> {
    if book.kind == BookKind::Dir {
        if let Some(p) = book.pages.get(idx) {
            let ext = page_ext(p);
            if crate::paint::is_paint_ext(&ext) {
                if let Some(img) = paint_thumb(Path::new(p)) {
                    return Some(img);
                }
                // 有的 .sai2 没写 `thum` 预览块：退回整页解码，再在小图上取缩略
                return decode_page(book, reader, idx);
            }
            // PSD / Photoshop TIFF / EXIF JPEG 自带缩略图：直接取内置小图，
            // 不用为了抽屉里一张小图把整张几千万像素的原图重新解一遍。
            if let Some(img) = crate::embed_thumb::embedded_thumbnail(Path::new(p)) {
                return Some(img);
            }
        }
    }
    decode_page(book, reader, idx)
}

fn full_rgba(img: DynamicImage) -> ([u32; 2], Vec<u8>) {
    let (w, h) = (img.width().max(1), img.height().max(1));
    let max_side = w.max(h);
    if max_side <= FULL_MAX_SIDE {
        let rgba = img.to_rgba8();
        return (
            [rgba.width().max(1), rgba.height().max(1)],
            rgba.into_raw(),
        );
    }
    let s = FULL_MAX_SIDE as f64 / max_side as f64;
    let nw = ((w as f64 * s).round() as u32).max(1);
    let nh = ((h as f64 * s).round() as u32).max(1);
    // 几千万像素的图不再交给 image 的单线程 Triangle 缩放（一次 4~6 秒）：
    // 直接读原生像素做并行盒式降采样，一遍出 RGBA，不额外抄一份整图。
    match &img {
        DynamicImage::ImageLuma8(b) => ([nw, nh], box_downscale::<u8, 1>(b.as_raw(), w, h, nw, nh)),
        DynamicImage::ImageLumaA8(b) => {
            ([nw, nh], box_downscale::<u8, 2>(b.as_raw(), w, h, nw, nh))
        }
        DynamicImage::ImageRgb8(b) => ([nw, nh], box_downscale::<u8, 3>(b.as_raw(), w, h, nw, nh)),
        DynamicImage::ImageRgba8(b) => {
            ([nw, nh], box_downscale::<u8, 4>(b.as_raw(), w, h, nw, nh))
        }
        DynamicImage::ImageLuma16(b) => {
            ([nw, nh], box_downscale::<u16, 1>(b.as_raw(), w, h, nw, nh))
        }
        DynamicImage::ImageLumaA16(b) => {
            ([nw, nh], box_downscale::<u16, 2>(b.as_raw(), w, h, nw, nh))
        }
        DynamicImage::ImageRgb16(b) => {
            ([nw, nh], box_downscale::<u16, 3>(b.as_raw(), w, h, nw, nh))
        }
        DynamicImage::ImageRgba16(b) => {
            ([nw, nh], box_downscale::<u16, 4>(b.as_raw(), w, h, nw, nh))
        }
        _ => {
            // 32F 等少见类型仍走 image 自带缩放
            let resized = img.resize_exact(nw, nh, image::imageops::FilterType::Triangle);
            let rgba = resized.to_rgba8();
            (
                [rgba.width().max(1), rgba.height().max(1)],
                rgba.into_raw(),
            )
        }
    }
}

trait Sample: Copy + Send + Sync {
    fn as_u32(self) -> u32;
}
impl Sample for u8 {
    #[inline(always)]
    fn as_u32(self) -> u32 {
        self as u32
    }
}
impl Sample for u16 {
    #[inline(always)]
    fn as_u32(self) -> u32 {
        (self >> 8) as u32
    }
}

/// 盒式降采样：每个目标像素取对应源矩形内所有像素的均值，按目标行 rayon 并行。
fn box_downscale<S: Sample, const CH: usize>(
    src: &[S],
    sw: u32,
    sh: u32,
    dw: u32,
    dh: u32,
) -> Vec<u8> {
    use rayon::prelude::*;
    let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
    let mut out = vec![0u8; dw * dh * 4];
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || src.len() < sw * sh * CH {
        return out;
    }
    out.par_chunks_mut(dw * 4).enumerate().for_each(|(dy, row)| {
        let y0 = dy * sh / dh;
        let mut y1 = (dy + 1) * sh / dh;
        if y1 <= y0 {
            y1 = y0 + 1;
        }
        let y1 = y1.min(sh);
        for dx in 0..dw {
            let x0 = dx * sw / dw;
            let mut x1 = (dx + 1) * sw / dw;
            if x1 <= x0 {
                x1 = x0 + 1;
            }
            let x1 = x1.min(sw);
            let mut acc = [0u32; 4];
            for y in y0..y1 {
                let mut p = (y * sw + x0) * CH;
                for _ in x0..x1 {
                    for c in 0..CH {
                        acc[c] += src[p + c].as_u32();
                    }
                    p += CH;
                }
            }
            let n = ((x1 - x0) * (y1 - y0)).max(1) as u32;
            let half = n / 2;
            let o = &mut row[dx * 4..dx * 4 + 4];
            match CH {
                1 => {
                    let v = ((acc[0] + half) / n) as u8;
                    o[0] = v;
                    o[1] = v;
                    o[2] = v;
                    o[3] = 255;
                }
                2 => {
                    let v = ((acc[0] + half) / n) as u8;
                    o[0] = v;
                    o[1] = v;
                    o[2] = v;
                    o[3] = ((acc[1] + half) / n) as u8;
                }
                3 => {
                    o[0] = ((acc[0] + half) / n) as u8;
                    o[1] = ((acc[1] + half) / n) as u8;
                    o[2] = ((acc[2] + half) / n) as u8;
                    o[3] = 255;
                }
                _ => {
                    o[0] = ((acc[0] + half) / n) as u8;
                    o[1] = ((acc[1] + half) / n) as u8;
                    o[2] = ((acc[2] + half) / n) as u8;
                    o[3] = ((acc[3] + half) / n) as u8;
                }
            }
        }
    });
    out
}

fn thumb_rgba(img: DynamicImage) -> ([u32; 2], Vec<u8>) {
    let (w, h) = (img.width().max(1), img.height().max(1));
    let tw = w.min(THUMB_W).max(1);
    let th = ((tw as f32 * h as f32 / w as f32).round() as u32).max(1);
    // 直接在 DynamicImage 上做缩略：不再先 to_rgba8 抄一份整图
    let small = image::imageops::thumbnail(&img, tw, th);
    ([small.width(), small.height()], small.into_raw())
}

/// 缩略图磁盘缓存：按「书源 + 页名 + 修改时间 + 大小」哈希，内容变了自然换 key。
fn thumb_cache_path(book: &Book, idx: usize) -> Option<PathBuf> {
    let page = book.pages.get(idx)?;
    let meta = std::fs::metadata(&book.path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    let key = format!(
        "2|{}|{}|{}|{}",
        book.path.display(),
        mtime,
        meta.len(),
        page
    );
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    Some(
        base.join(crate::DATA_DIR)
            .join("thumbs")
            .join(format!("{h:016x}.png")),
    )
}

fn load_thumb(book: &Book, idx: usize) -> Option<([u32; 2], Vec<u8>)> {
    let p = thumb_cache_path(book, idx)?;
    let img = image::open(p).ok()?.to_rgba8();
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return None;
    }
    Some(([w, h], img.into_raw()))
}

fn save_thumb(book: &Book, idx: usize, size: [u32; 2], rgba: &[u8]) {
    let Some(p) = thumb_cache_path(book, idx) else {
        return;
    };
    let Some(img) = image::RgbaImage::from_raw(size[0], size[1], rgba.to_vec()) else {
        return;
    };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if img.save(&p).is_ok() {
        prune_thumb_cache(&p);
    }
}

/// 缓存目录留最近 3000 张，超了删最老的；不用每张都扫目录。
fn prune_thumb_cache(keep: &Path) {
    static WRITES: AtomicU32 = AtomicU32::new(0);
    if WRITES.fetch_add(1, Ordering::Relaxed) % 64 != 0 {
        return;
    }
    let Some(dir) = keep.parent() else { return };
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .filter(|e| e.path().extension().map(|x| x == "png").unwrap_or(false))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if files.len() <= 3000 {
        return;
    }
    files.sort_by_key(|f| f.0);
    let drop = files.len() - 3000;
    for (_, p) in files.into_iter().take(drop) {
        let _ = std::fs::remove_file(p);
    }
}
