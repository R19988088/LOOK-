// release 版不要弹黑色控制台窗口；debug 版留着，方便看日志和 panic
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod assoc;
mod book;
mod decode;
mod embed_thumb;
mod paint;
mod psd;
mod ui;

use std::sync::Arc;
use std::time::Duration;

use ui::{Actions, Viewer};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{ElementState, MouseButton, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{CursorIcon, ResizeDirection, Window, WindowId};

/// 用户数据目录名：沿用旧的 comicpp，改名后最近记录、窗口状态、封面缓存都不丢。
pub(crate) const DATA_DIR: &str = "comicpp";

/// 临时启动性能追踪（PICPLUS_TRACE=1 时写 %TEMP%\picplus_trace.log）
pub(crate) fn trace(msg: &str) {
    use std::io::Write;
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("PICPLUS_TRACE").is_some()) {
        return;
    }
    let path = std::env::temp_dir().join("picplus_trace.log");
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    // 整行一次写入：多个解码线程同时打点时也不会把两行拼在一起
    let line = format!("{ms} {msg}\n");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// 上次退出时的窗口位置/尺寸，以及单双页和漫画左右朝向
#[derive(Clone, Copy, Default)]
struct UiState {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    spread: bool,
    swap: bool,
    valid: bool,
}

fn state_path() -> Option<std::path::PathBuf> {
    let base = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    Some(base.join(DATA_DIR).join("state.txt"))
}

fn load_state() -> UiState {
    let mut st = UiState::default();
    let Some(f) = state_path() else { return st };
    let Ok(s) = std::fs::read_to_string(f) else { return st };
    for line in s.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        match k.trim() {
            "x" => st.x = v.parse().unwrap_or(0.0),
            "y" => st.y = v.parse().unwrap_or(0.0),
            "w" => st.w = v.parse().unwrap_or(0.0),
            "h" => st.h = v.parse().unwrap_or(0.0),
            "spread" => st.spread = v == "1",
            "swap" => st.swap = v == "1",
            _ => {}
        }
    }
    // 太小或明显跑到屏幕外的就当没记过（显示器换过之后别把人扔到看不见的地方）
    st.valid = st.w >= 400.0 && st.h >= 300.0 && st.x > -2000.0 && st.y > -2000.0;
    st
}

struct Gfx {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    renderer: egui_wgpu::Renderer,
}

impl Gfx {
    fn new(window: Arc<Window>) -> Self {
        trace("gfx: begin");
        // 字体文件（微软雅黑 20MB+）在后台线程读，和下面的 GPU 初始化并行，省掉 ~200ms 串行等待
        let fonts_job = std::thread::spawn(load_font_files);
        let size = window.inner_size();
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let surface = instance
            .create_surface(window.clone())
            .expect("创建 surface 失败");
        trace("gfx: surface ok");
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .expect("没有可用的 GPU 适配器");
        trace("gfx: adapter ok");

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("picplus"),
            required_features: wgpu::Features::empty(),
            // 长条漫画动辄 8000px 高，纹理上限直接吃适配器上限
            required_limits: adapter.limits(),
            ..Default::default()
        }))
        .expect("创建 GPU 设备失败");
        trace("gfx: device ok");

        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .expect("surface 配置失败");
        config.present_mode = wgpu::PresentMode::AutoVsync;
        surface.configure(&device, &config);

        let egui_ctx = egui::Context::default();
        egui_ctx.set_visuals(egui::Visuals::dark());
        let loaded_fonts = fonts_job.join().unwrap_or([None, None]);
        install_fonts(&egui_ctx, loaded_fonts);
        trace("gfx: fonts ok");

        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            None,
            Some(8192),
        );

        let renderer = egui_wgpu::Renderer::new(&device, config.format, Default::default());

        Self {
            surface,
            device,
            queue,
            config,
            egui_ctx,
            egui_state,
            renderer,
        }
    }

    fn resize(&mut self, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        self.config.width = size.width;
        self.config.height = size.height;
        self.surface.configure(&self.device, &self.config);
    }
}

/// 参考项目的做法：给无标题栏窗口套上系统窗口外观（DWM 负责圆角与投影）。
#[cfg(target_os = "windows")]
fn apply_window_appearance(window: &Window, light: bool) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_BORDER_COLOR: u32 = 34;

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(hwnd: isize, attr: u32, pv: *const core::ffi::c_void, cb: u32)
            -> i32;
    }

    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(w) = handle.as_raw() else {
        return;
    };
    let hwnd = w.hwnd.get();
    let dark: i32 = if light { 0 } else { 1 };
    // COLORREF（0x00BBGGRR）：DWM 描边不吃 alpha，用与浅底预混的深灰做出半透明观感
    let border: u32 = if light { 0x0076_7070 } else { 0x000C_0A0A };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark as *const i32).cast(),
            4,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&border as *const u32).cast(),
            4,
        );
    }
}

/// 窗口 / 任务栏图标：编译期把 PNG 打进 exe，跑起来再解成 RGBA
fn app_icon() -> Option<winit::window::Icon> {
    let bytes = include_bytes!("../assets/icon.png");
    let img = image::load_from_memory(bytes).ok()?.into_rgba8();
    let (w, h) = img.dimensions();
    winit::window::Icon::from_rgba(img.into_raw(), w, h).ok()
}

/// 窗口还没画第一帧时，让系统用界面底色去擦背景：
/// 这样启动那零点几秒是「一块浅色」，而不是白底 + 底下一条黑。
#[cfg(target_os = "windows")]
fn set_window_background(window: &Window, light: bool) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    const GCLP_HBRBACKGROUND: i32 = -10;

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn CreateSolidBrush(color: u32) -> isize;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetClassLongPtrW(hwnd: isize, index: i32, value: isize) -> isize;
    }

    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(w) = handle.as_raw() else {
        return;
    };
    // COLORREF 是 0x00BBGGRR，和 wgpu 的 0..1 顺序反过来
    let color: u32 = if light { 0x00F5_F1F1 } else { 0x000C_0909 };
    unsafe {
        let brush = CreateSolidBrush(color);
        if brush != 0 {
            SetClassLongPtrW(w.hwnd.get(), GCLP_HBRBACKGROUND, brush);
        }
    }
}

fn read_first_font(paths: &[&str]) -> Option<Vec<u8>> {
    for path in paths {
        if let Ok(bytes) = std::fs::read(path) {
            return Some(bytes);
        }
    }
    None
}

fn load_font_files() -> [Option<Vec<u8>>; 2] {
    // 西文/数字优先用 Segoe UI（比等线干净得多），中文回退微软雅黑 Light。
    let latin: &[&str] = &[
        r"C:\Windows\Fonts\segoeui.ttf",
        "/System/Library/Fonts/SFNS.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    ];
    let cjk: &[&str] = &[
        r"C:\Windows\Fonts\msyhl.ttc",
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\Deng.ttf",
        "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        "/usr/share/fonts/opentype/noto/NotoSansCJKsc-Regular.otf",
    ];
    [read_first_font(latin), read_first_font(cjk)]
}

fn install_fonts(ctx: &egui::Context, mut loaded: [Option<Vec<u8>>; 2]) {
    let mut fonts = egui::FontDefinitions::default();
    let mut installed: Vec<&str> = Vec::new();
    for (key, bytes) in [("ui", loaded[0].take()), ("cjk", loaded[1].take())] {
        if let Some(bytes) = bytes {
            let mut data = egui::FontData::from_owned(bytes);
            data.index = 0;
            fonts.font_data.insert(key.to_owned(), data.into());
            installed.push(key);
        }
    }

    let prop = fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default();
    for key in installed.iter().rev() {
        prop.insert(0, (*key).to_owned());
    }
    let mono = fonts
        .families
        .entry(egui::FontFamily::Monospace)
        .or_default();
    for key in installed.iter().rev() {
        mono.push((*key).to_owned());
    }
    ctx.set_fonts(fonts);
}

#[derive(Default)]
struct App {
    window: Option<Arc<Window>>,
    gfx: Option<Gfx>,
    viewer: Viewer,
    pending: Actions,
    /// 性能自测：自动连续翻页并记录帧时间
    auto: bool,
    frames: u64,
    acc: f64,
    worst: f64,
    /// 鼠标当前命中的窗口边缘（用于无边框窗口的自定义 resize）
    resize_plan: Option<ResizeDirection>,
    /// 左上角记下来的界面状态：窗口几何 + 单双页 + 左右朝向
    ui_state: UiState,
    /// 上次写盘时间，拖动窗口时别每帧都写
    last_state_save: Option<std::time::Instant>,
    /// 下一次主动唤醒时间（等解码结果 / 短动画）：到点由事件循环叫醒重绘，
    /// 不在这里空转 request_redraw
    wake_at: Option<std::time::Instant>,
}

impl App {
    /// 把窗口几何 + 单双页 + 左右朝向记下来，下次启动照原样回来
    fn save_ui_state(&mut self, force: bool) {
        let Some(w) = self.window.clone() else { return };
        if !force {
            if let Some(t) = self.last_state_save {
                if t.elapsed() < Duration::from_millis(500) {
                    return;
                }
            }
        }
        self.last_state_save = Some(std::time::Instant::now());
        let sf = w.scale_factor().max(0.1);
        let size = w.inner_size();
        let pos = w.outer_position().ok();
        let (spread, swap) = self.viewer.spread_state();
        let Some(f) = state_path() else { return };
        if let Some(dir) = f.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let body = format!(
            "x={}\ny={}\nw={}\nh={}\nspread={}\nswap={}\n",
            pos.map(|p| p.x as f64 / sf).unwrap_or(0.0),
            pos.map(|p| p.y as f64 / sf).unwrap_or(0.0),
            size.width as f64 / sf,
            size.height as f64 / sf,
            spread as u8,
            swap as u8
        );
        let _ = std::fs::write(f, body);
    }

    fn render(&mut self) -> Option<Duration> {
        let t0 = std::time::Instant::now();
        let window = self.window.clone()?;
        let gfx = self.gfx.as_mut()?;

        // 窗口在 GPU 初始化期间可能已经被系统改过尺寸（恢复 DPI / 位置时很常见）。
        // 每帧先把 surface 对齐到当前窗口：否则第一帧会按旧尺寸出图，
        // 下面空出来的一条就是纯黑的——这就是启动时那块黑块。
        let now_size = window.inner_size();
        if now_size.width == 0 || now_size.height == 0 {
            return Some(Duration::from_millis(50));
        }
        if now_size.width != gfx.config.width || now_size.height != gfx.config.height {
            gfx.resize(now_size);
        }

        let ppp = window.scale_factor() as f32;
        let ctx = gfx.egui_ctx.clone();
        ctx.set_pixels_per_point(ppp);
        let raw_input = gfx.egui_state.take_egui_input(&window);
        let mut full_output = ctx.run_ui(raw_input, |ui| {
            self.pending = self.viewer.ui(ui);
        });
        gfx.egui_state
            .handle_platform_output(&window, full_output.platform_output);

        let paint_jobs = gfx
            .egui_ctx
            .tessellate(full_output.shapes, full_output.pixels_per_point);
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [gfx.config.width, gfx.config.height],
            pixels_per_point: full_output.pixels_per_point,
        };

        let mut textures_delta = std::mem::take(&mut full_output.textures_delta);
        for (id, deltas) in &textures_delta.set {
            for delta in deltas {
                gfx.renderer
                    .update_texture(&gfx.device, &gfx.queue, *id, delta);
            }
        }

        let output = match gfx.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t)
            | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                gfx.surface.configure(&gfx.device, &gfx.config);
                return Some(Duration::ZERO);
            }
            _ => return Some(Duration::ZERO),
        };

        let view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = gfx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("frame") });

        let user_bufs =
            gfx.renderer
                .update_buffers(&gfx.device, &gfx.queue, &mut encoder, &paint_jobs, &screen);

        {
            let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("egui"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        // 底色跟界面底色一致：万一有一帧没盖满，也不该闪出一块黑
                        load: wgpu::LoadOp::Clear(if self.viewer.theme_is_light() {
                            wgpu::Color {
                                r: 0.945,
                                g: 0.945,
                                b: 0.961,
                                a: 1.0,
                            }
                        } else {
                            wgpu::Color {
                                r: 0.035,
                                g: 0.035,
                                b: 0.047,
                                a: 1.0,
                            }
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut pass = pass.forget_lifetime();
            gfx.renderer.render(&mut pass, &paint_jobs, &screen);
        }

        gfx.queue
            .submit(user_bufs.into_iter().chain(std::iter::once(encoder.finish())));
        gfx.queue.present(output);

        for id in &textures_delta.free {
            gfx.renderer.free_texture(id);
        }
        textures_delta.clear();

        let delay = full_output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|v| v.repaint_delay)
            .unwrap_or(Duration::MAX);

        let frame_time = t0.elapsed().as_secs_f64();
        self.frames += 1;
        self.acc += frame_time;
        self.worst = self.worst.max(frame_time);
        if self.frames % 40 == 0 {
            use std::io::Write;
            let line = format!(
                "frames={} avg_ms={:.2} worst_ms={:.2} page={}/{}\n",
                self.frames,
                self.acc / 40.0 * 1000.0,
                self.worst * 1000.0,
                self.viewer.current + 1,
                self.viewer.total_public()
            );
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(r"E:\000 app\comic++\testdata\perf.txt")
                .and_then(|mut f| f.write_all(line.as_bytes()));
            self.acc = 0.0;
            self.worst = 0.0;
        }
        if self.auto {
            if self.frames % 3 == 0 {
                self.viewer.next_public();
            }
            return Some(Duration::ZERO);
        }
        Some(delay)
    }

    fn apply_actions(&mut self, window: &Arc<Window>, a: Actions) {
        if let Some((idx, follow_strip)) = a.goto {
            self.viewer.goto_public(idx, follow_strip);
        }
        if a.drag {
            let _ = window.drag_window();
        }
        if a.close {
            self.save_ui_state(true);
            std::process::exit(0);
        }
        if a.minimize {
            window.set_minimized(true);
        }
        if a.maximize {
            window.set_maximized(!window.is_maximized());
        }
        if a.open_dialog {
            if let Some(path) = rfd::FileDialog::new()
                .add_filter(
                    "图片 / 漫画",
                    &[
                        "zip", "cbz", "7z", "cb7", "jpg", "jpeg", "jfif", "png", "webp", "gif",
                        "bmp", "tif", "tiff", "avif", "tga", "jp2", "qoi", "psd", "sai",
                        "sai2", "sssp",
                    ],
                )
                .pick_file()
            {
                self.viewer.open(&path);
                window.request_redraw();
            }
        }
        if let Some(path) = a.open_path {
            self.viewer.open(&path);
            window.request_redraw();
        }
        if a.toggle_theme {
            self.viewer.toggle_theme();
            #[cfg(target_os = "windows")]
            {
                apply_window_appearance(window, self.viewer.theme_is_light());
                set_window_background(window, self.viewer.theme_is_light());
            }
            window.request_redraw();
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        trace("resumed: enter");
        if self.window.is_some() {
            return;
        }
        let st = load_state();
        self.ui_state = st;
        // 命令行显式要双页时以命令行为准，别被上次的状态盖住
        let forced = std::env::args().any(|a| {
            a == "--spread" || a == "--demo-spread" || a == "--demo-spread-hold"
        });
        if !forced {
            self.viewer.set_spread_state(st.spread, st.swap);
        }
        let mut attrs = Window::default_attributes()
            .with_title("图+ · Pic+")
            .with_decorations(false)
            // 先藏一下：等背景刷子换成界面底色再亮出来，避免先闪一眼系统白底
            .with_visible(false)
            .with_window_icon(app_icon())
            .with_inner_size(if st.valid {
                LogicalSize::new(st.w, st.h)
            } else {
                LogicalSize::new(1180.0, 690.0)
            })
            .with_min_inner_size(LogicalSize::new(680.0, 460.0));
        if st.valid {
            attrs = attrs.with_position(winit::dpi::LogicalPosition::new(st.x, st.y));
        }
        // 和参考项目一样：无标题栏窗口留 1px 非客户区，DWM 才会画标准的窗口投影和圆角
        #[cfg(target_os = "windows")]
        let attrs = {
            use winit::platform::windows::WindowAttributesExtWindows;
            attrs.with_undecorated_shadow(true)
        };
        let window = Arc::new(event_loop.create_window(attrs).expect("创建窗口失败"));
        trace("resumed: window created");
        // 先把系统擦背景的刷子换成界面底色，再亮出来：启动过程里不会出现白底/黑块
        #[cfg(target_os = "windows")]
        set_window_background(&window, self.viewer.theme_is_light());
        window.set_visible(true);
        window.focus_window();
        // 双页 / 左右朝向跟着上次走：漫画的「右开」不用每本书重设一遍
        let (spread, swap) = self.viewer.spread_state();
        self.ui_state.spread = spread;
        self.ui_state.swap = swap;
        #[cfg(target_os = "windows")]
        apply_window_appearance(&window, self.viewer.theme_is_light());
        self.gfx = Some(Gfx::new(window.clone()));
        trace("resumed: Gfx::new done");
        self.window = Some(window.clone());
        // 先把第一帧真正画出来再进事件循环，省得空窗多闪一下
        let _ = self.render();
        trace("resumed: first render done");
        event_loop.set_control_flow(ControlFlow::Wait);
        window.request_redraw();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(window) = self.window.clone() else {
            return;
        };
        if id != window.id() {
            return;
        }

        let mut wants_repaint = false;
        if let Some(gfx) = self.gfx.as_mut() {
            let resp = gfx.egui_state.on_window_event(&window, &event);
            wants_repaint = resp.repaint;
        }

        match event {
            WindowEvent::CloseRequested => {
                self.save_ui_state(true);
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if let Some(gfx) = self.gfx.as_mut() {
                    gfx.resize(size);
                }
                self.save_ui_state(false);
                window.request_redraw();
            }
            WindowEvent::Moved(_) => self.save_ui_state(false),
            WindowEvent::ScaleFactorChanged { .. } => window.request_redraw(),
            WindowEvent::RedrawRequested => {
                let delay = self.render();
                let pending = std::mem::take(&mut self.pending);
                self.apply_actions(&window, pending);
                match delay {
                    Some(d) if d.is_zero() => {
                        // 立刻还要画：例如拖拽 / 动画进行中
                        self.wake_at = None;
                        window.request_redraw();
                    }
                    Some(d) if d <= Duration::from_millis(50) => {
                        // 等解码结果 / 短动画：约好时间由事件循环到点叫醒，
                        // 不在主线程空转 request_redraw（既省 CPU，也不跟解码线程抢核心）
                        self.wake_at = Some(
                            std::time::Instant::now()
                                + d.max(Duration::from_millis(4)),
                        );
                    }
                    _ => {
                        self.wake_at = None;
                    }
                }
            }
            WindowEvent::DroppedFile(path) => {
                self.viewer.open(&path);
                window.request_redraw();
            }
            WindowEvent::CursorMoved { position, .. } => {
                // 自己记一份指针，双页拖拽不看 egui 的 pointer（合成输入下它常常不动）；
                // 但 --demo-drag 自测时这条通道归演示脚本独占，别被真鼠标插一脚
                let sf = window.scale_factor().max(0.1) as f32;
                if !self.viewer.demo_lock() {
                    self.viewer
                        .set_pointer(position.x as f32 / sf, position.y as f32 / sf);
                }
                let sz = window.inner_size();
                let b = 7.0 * window.scale_factor();
                let (w, h) = (sz.width as f64, sz.height as f64);
                let left = position.x < b;
                let right = position.x > w - b;
                let top = position.y < b;
                let bottom = position.y > h - b;
                let dir = match (left, right, top, bottom) {
                    (true, _, true, _) => Some(ResizeDirection::NorthWest),
                    (_, true, true, _) => Some(ResizeDirection::NorthEast),
                    (true, _, _, true) => Some(ResizeDirection::SouthWest),
                    (_, true, _, true) => Some(ResizeDirection::SouthEast),
                    (true, _, _, _) => Some(ResizeDirection::West),
                    (_, true, _, _) => Some(ResizeDirection::East),
                    (_, _, true, _) => Some(ResizeDirection::North),
                    (_, _, _, true) => Some(ResizeDirection::South),
                    _ => None,
                };
                if self.resize_plan != dir {
                    self.resize_plan = dir;
                    window.set_cursor(match dir {
                        Some(ResizeDirection::North | ResizeDirection::South) => CursorIcon::NsResize,
                        Some(ResizeDirection::East | ResizeDirection::West) => CursorIcon::EwResize,
                        Some(ResizeDirection::NorthWest | ResizeDirection::SouthEast) => {
                            CursorIcon::NwseResize
                        }
                        Some(_) => CursorIcon::NeswResize,
                        None => CursorIcon::Default,
                    });
                }
                // 鼠标一动就重画：双页拖拽要跟手，不能等 egui 说要不要
                window.request_redraw();
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                if !self.viewer.demo_lock() {
                    self.viewer
                        .pointer_button(state == ElementState::Pressed);
                }
                if state == ElementState::Pressed {
                    if let Some(dir) = self.resize_plan {
                        let _ = window.drag_resize_window(dir);
                    }
                }
                // 拖拽要逐帧跟手，egui 不一定认这些事件
                window.request_redraw();
            }
            _ => {
                if wants_repaint {
                    window.request_redraw();
                }
            }
        }
    }

    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: StartCause) {
        // 上次约好的唤醒时间到了：重绘一帧（pump 会取走 worker 解好的图）
        if matches!(cause, StartCause::ResumeTimeReached { .. }) && self.wake_at.take().is_some()
        {
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        match self.wake_at {
            Some(t) => event_loop.set_control_flow(ControlFlow::WaitUntil(t)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    // 安装器 / 脚本用：静默把 图+ 写进所有支持格式的「打开方式」，不改默认程序
    if args.iter().any(|a| a == "--associate") {
        let _ = assoc::associate();
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--mk7z") {
        let src = &args[i + 1];
        let dst = &args[i + 2];
        match sevenz_rust2::compress_to_path(src, dst) {
            Ok(_) => println!("ok {dst}"),
            Err(e) => println!("err {e}"),
        }
        return;
    }
    let event_loop = EventLoop::new().expect("创建事件循环失败");
    trace("main: start");
    let mut app = App::default();
    trace("main: Viewer::new done");
    if args.iter().any(|a| a == "--auto") {
        app.auto = true;
    }
    for path in args.iter().skip(1).filter(|a| !a.starts_with("--")) {
        app.viewer.open(std::path::Path::new(path));
        trace("main: open done");
    }
    event_loop.run_app(&mut app).expect("运行失败");
}
