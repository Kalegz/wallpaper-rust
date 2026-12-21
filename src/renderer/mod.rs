pub mod image_backend;
pub mod scaling;
pub mod shader_backend;
pub mod video_backend;

use crate::config::{AppConfig, FpsMode, ScaleMode, ScalingFilter, WallpaperKind};
use crate::pause::PlaybackState;
use image_backend::ImageBackend;
use shader_backend::ShaderBackend;
use std::path::Path;
use video_backend::{MfGuard, VideoBackend};
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_COMPARISON_ALWAYS, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_CULL_NONE, D3D11_FILL_SOLID, D3D11_FILTER_ANISOTROPIC,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_RASTERIZER_DESC,
    D3D11_SAMPLER_DESC, D3D11_SDK_VERSION, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_VIEWPORT,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    IDXGIAdapter, IDXGIDevice, IDXGIFactory2, IDXGISwapChain1,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::core::Interface;

pub enum ActiveBackend {
    Image(ImageBackend),
    Shader(ShaderBackend),
    Video(Box<VideoBackend>),
}

pub struct Renderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    rtv: Option<ID3D11RenderTargetView>,
    linear_sampler: ID3D11SamplerState,
    point_sampler: ID3D11SamplerState,
    aniso_sampler: ID3D11SamplerState,
    _rasterizer: ID3D11RasterizerState,
    pub output_width: u32,
    pub output_height: u32,
    backend: ActiveBackend,
    qpc_freq: i64,
    last_shader_qpc: i64,
    needs_static_redraw: bool,
}

impl Renderer {
    pub fn new(hwnd: HWND, width: u32, height: u32, cfg: &AppConfig) -> Result<Self, String> {
        let width = width.max(1);
        let height = height.max(1);

        let (device, context) = create_d3d11_device_with_mt()?;

        let dxgi_device: IDXGIDevice = device
            .cast()
            .map_err(|e| format!("Cast IDXGIDevice gagal: {e}"))?;
        let adapter: IDXGIAdapter = unsafe { dxgi_device.GetAdapter() }
            .map_err(|e| format!("GetAdapter gagal: {e}"))?;
        let factory: IDXGIFactory2 = unsafe { adapter.GetParent() }
            .map_err(|e| format!("GetParent IDXGIFactory2 gagal: {e}"))?;

        let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };

        let swap_chain =
            unsafe { factory.CreateSwapChainForHwnd(&device, hwnd, &sc_desc, None, None) }
                .map_err(|e| format!("CreateSwapChainForHwnd gagal: {e}"))?;
        unsafe {
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
        }

        let rtv = create_backbuffer_rtv(&device, &swap_chain)?;
        let linear_sampler = create_sampler(&device, D3D11_FILTER_MIN_MAG_MIP_LINEAR, 1)?;
        let point_sampler = create_sampler(&device, D3D11_FILTER_MIN_MAG_MIP_POINT, 1)?;
        let aniso_sampler = create_sampler(&device, D3D11_FILTER_ANISOTROPIC, 16)?;
        let rasterizer = create_rasterizer(&device)?;

        unsafe {
            context.RSSetState(&rasterizer);
            set_viewport(&context, width, height);
        }

        let mut qpc_freq = 1i64;
        let mut now_qpc = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut qpc_freq);
            let _ = QueryPerformanceCounter(&mut now_qpc);
        }

        let backend = match load_backend_from_config(&device, &context, cfg) {
            Ok(b) => b,
            Err(err) => {
                crate::log_error!(
                    "Gagal memuat wallpaper awal dari config: {err}. Fallback ke shader bawaan."
                );
                ActiveBackend::Shader(ShaderBackend::new_default(&device)?)
            }
        };

        let renderer = Self {
            device,
            context,
            swap_chain,
            rtv: Some(rtv),
            linear_sampler,
            point_sampler,
            aniso_sampler,
            _rasterizer: rasterizer,
            output_width: width,
            output_height: height,
            backend,
            qpc_freq: qpc_freq.max(1),
            last_shader_qpc: now_qpc,
            needs_static_redraw: true,
        };

        renderer.render_current_and_present(cfg.scale_mode, cfg.scaling_filter);
        Ok(renderer)
    }

    pub fn resize(
        &mut self,
        width: u32,
        height: u32,
        scale_mode: ScaleMode,
        scaling_filter: ScalingFilter,
    ) {
        let width = width.max(1);
        let height = height.max(1);
        if width == self.output_width && height == self.output_height {
            return;
        }

        unsafe {
            self.context.OMSetRenderTargets(None, None);
            self.context.Flush();
        }
        self.rtv = None;

        if let Err(e) = unsafe {
            self.swap_chain.ResizeBuffers(
                2,
                width,
                height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG(0),
            )
        } {
            crate::log_error!("ResizeBuffers ({width}x{height}) gagal: {e}");
        }

        match create_backbuffer_rtv(&self.device, &self.swap_chain) {
            Ok(new_rtv) => {
                self.rtv = Some(new_rtv);
                self.output_width = width;
                self.output_height = height;
                unsafe {
                    set_viewport(&self.context, width, height);
                }
                self.needs_static_redraw = true;
                self.render_current_and_present(scale_mode, scaling_filter);
                crate::log_info!("Swap chain di-resize ke piksel fisik {}x{}", width, height);
            }
            Err(e) => crate::log_error!("Recreate RTV setelah resize gagal: {e}"),
        }
    }

    pub fn reload_from_config(&mut self, cfg: &AppConfig) -> Result<(), String> {
        let new_backend = load_backend_from_config(&self.device, &self.context, cfg)?;
        self.backend = new_backend;
        self.needs_static_redraw = true;
        unsafe {
            let _ = QueryPerformanceCounter(&mut self.last_shader_qpc);
        }
        self.render_current_and_present(cfg.scale_mode, cfg.scaling_filter);
        Ok(())
    }

    pub fn set_muted(&mut self, muted: bool) {
        if let ActiveBackend::Video(v) = &mut self.backend {
            v.set_muted(muted);
        }
    }

    pub fn on_pause(&mut self) {
        if let ActiveBackend::Video(v) = &mut self.backend {
            v.on_pause();
        }
    }

    pub fn on_resume(&mut self) {
        unsafe {
            let _ = QueryPerformanceCounter(&mut self.last_shader_qpc);
        }
        if let ActiveBackend::Video(v) = &mut self.backend {
            v.on_resume();
        }
        self.needs_static_redraw = true;
    }

    pub fn request_redraw(&mut self) {
        self.needs_static_redraw = true;
    }

    #[allow(dead_code)]
    pub fn is_animated(&self) -> bool {
        matches!(self.backend, ActiveBackend::Video(_) | ActiveBackend::Shader(_))
    }

    pub fn next_wait_ms(&self, paused: bool, fps_mode: FpsMode) -> Option<u32> {
        if paused {
            return None;
        }
        match &self.backend {
            ActiveBackend::Image(_) => {
                if self.needs_static_redraw {
                    Some(0)
                } else {
                    None
                }
            }
            ActiveBackend::Shader(_) => {
                let target_fps = fps_mode.target_fps().unwrap_or(60).max(1);
                let frame_ticks = self.qpc_freq / (target_fps as i64);
                let mut now = 0i64;
                unsafe {
                    let _ = QueryPerformanceCounter(&mut now);
                }
                let due = self.last_shader_qpc + frame_ticks;
                if now >= due {
                    Some(0)
                } else {
                    let ms = ((due - now) * 1000) / self.qpc_freq;
                    Some((ms as u32).clamp(1, 33))
                }
            }
            ActiveBackend::Video(v) => Some(v.next_wait_ms(fps_mode)),
        }
    }

    pub fn tick_and_render(
        &mut self,
        paused: bool,
        scale_mode: ScaleMode,
        scaling_filter: ScalingFilter,
        fps_mode: FpsMode,
    ) -> Result<(), String> {
        if self.needs_static_redraw {
            self.render_current_and_present(scale_mode, scaling_filter);
            self.needs_static_redraw = false;
            if paused {
                return Ok(());
            }
        }
        if paused {
            return Ok(());
        }

        let Some(ref rtv) = self.rtv else {
            return Ok(());
        };

        match &mut self.backend {
            ActiveBackend::Image(_) => Ok(()),
            ActiveBackend::Shader(s) => {
                let target_fps = fps_mode.target_fps().unwrap_or(60).max(1);
                let frame_ticks = self.qpc_freq / (target_fps as i64);
                let mut now = 0i64;
                unsafe {
                    let _ = QueryPerformanceCounter(&mut now);
                }
                let elapsed_ticks = now - self.last_shader_qpc;
                if elapsed_ticks >= frame_ticks {
                    let dt = (elapsed_ticks as f64 / self.qpc_freq as f64).min(0.1) as f32;
                    self.last_shader_qpc = now;
                    s.advance(dt);
                    s.render(
                        &self.context,
                        rtv,
                        self.output_width,
                        self.output_height,
                        dt,
                    );
                    unsafe {
                        let _ = self.swap_chain.Present(1, DXGI_PRESENT(0));
                    }
                }
                Ok(())
            }
            ActiveBackend::Video(v) => {
                if v.tick_and_upload(&self.device, &self.context, fps_mode)? {
                    v.render(
                        &self.context,
                        rtv,
                        &self.linear_sampler,
                        &self.point_sampler,
                        self.output_width,
                        self.output_height,
                        scale_mode,
                        scaling_filter,
                    );
                    unsafe {
                        let _ = self.swap_chain.Present(1, DXGI_PRESENT(0));
                    }
                }
                Ok(())
            }
        }
    }

    pub fn render_current_and_present(&self, scale_mode: ScaleMode, scaling_filter: ScalingFilter) {
        let Some(ref rtv) = self.rtv else {
            return;
        };
        match &self.backend {
            ActiveBackend::Image(img) => {
                img.render(
                    &self.context,
                    rtv,
                    &self.linear_sampler,
                    &self.point_sampler,
                    &self.aniso_sampler,
                    self.output_width,
                    self.output_height,
                    scale_mode,
                    scaling_filter,
                );
            }
            ActiveBackend::Shader(s) => {
                s.render(
                    &self.context,
                    rtv,
                    self.output_width,
                    self.output_height,
                    0.0,
                );
            }
            ActiveBackend::Video(v) => {
                v.render(
                    &self.context,
                    rtv,
                    &self.linear_sampler,
                    &self.point_sampler,
                    self.output_width,
                    self.output_height,
                    scale_mode,
                    scaling_filter,
                );
            }
        }
        unsafe {
            let _ = self.swap_chain.Present(1, DXGI_PRESENT(0));
        }
    }

    pub fn status_text(&self, state: PlaybackState, fps_mode: FpsMode) -> String {
        let state_str = state.label_id();
        match &self.backend {
            ActiveBackend::Video(v) => {
                let (sw, sh) = v.metadata.aperture.effective_display_size();
                let fps_str = match fps_mode.target_fps() {
                    Some(cap) => format!("{cap}"),
                    None => v
                        .metadata
                        .fps
                        .map(|f| {
                            if (f - f.round()).abs() < 0.05 {
                                format!("{}", f.round() as u32)
                            } else {
                                format!("{f:.2}")
                            }
                        })
                        .unwrap_or_else(|| "?".to_string()),
                };
                format!(
                    "{} | {}x{} @ {} fps → Output {}x{}",
                    state_str, sw, sh, fps_str, self.output_width, self.output_height
                )
            }
            ActiveBackend::Image(img) => format!(
                "{} | Gambar {}x{} → Output {}x{}",
                state_str, img.width, img.height, self.output_width, self.output_height
            ),
            ActiveBackend::Shader(s) => {
                let fps = fps_mode.target_fps().unwrap_or(60);
                format!(
                    "{} | Shader {} @ {} fps → Output {}x{}",
                    state_str, s.label, fps, self.output_width, self.output_height
                )
            }
        }
    }
}

fn load_backend_from_config(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    cfg: &AppConfig,
) -> Result<ActiveBackend, String> {
    match cfg.kind {
        WallpaperKind::DefaultShader => Ok(ActiveBackend::Shader(ShaderBackend::new_default(device)?)),
        WallpaperKind::Shader => {
            let p = cfg
                .path
                .as_deref()
                .ok_or_else(|| "Path shader kosong di config".to_string())?;
            Ok(ActiveBackend::Shader(ShaderBackend::from_file(device, p)?))
        }
        WallpaperKind::Image => {
            let p = cfg
                .path
                .as_deref()
                .ok_or_else(|| "Path gambar kosong di config".to_string())?;
            Ok(ActiveBackend::Image(ImageBackend::from_file(device, context, p)?))
        }
        WallpaperKind::Video => {
            let p = cfg
                .path
                .as_deref()
                .ok_or_else(|| "Path video kosong di config".to_string())?;
            Ok(ActiveBackend::Video(Box::new(VideoBackend::open(
                device,
                context,
                p,
                cfg.muted,
            )?)))
        }
    }
}

pub fn create_d3d11_device_with_mt() -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;

    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .map_err(|e| format!("D3D11CreateDevice gagal: {e}"))?;

    let device = device.ok_or_else(|| "D3D11CreateDevice mengembalikan device None".to_string())?;
    let context = context.ok_or_else(|| "D3D11CreateDevice mengembalikan context None".to_string())?;

    let mt: ID3D11Multithread = device
        .cast()
        .map_err(|e| format!("Cast ID3D11Multithread gagal: {e}"))?;
    unsafe {
        let _ = mt.SetMultithreadProtected(true);
    }

    Ok((device, context))
}

fn create_backbuffer_rtv(
    device: &ID3D11Device,
    swap_chain: &IDXGISwapChain1,
) -> Result<ID3D11RenderTargetView, String> {
    let back_buffer: ID3D11Texture2D = unsafe { swap_chain.GetBuffer(0) }
        .map_err(|e| format!("IDXGISwapChain1::GetBuffer(0) gagal: {e}"))?;
    let mut rtv: Option<ID3D11RenderTargetView> = None;
    unsafe { device.CreateRenderTargetView(&back_buffer, None, Some(&mut rtv)) }
        .map_err(|e| format!("CreateRenderTargetView gagal: {e}"))?;
    rtv.ok_or_else(|| "CreateRenderTargetView mengembalikan None".to_string())
}

fn create_sampler(
    device: &ID3D11Device,
    filter: windows::Win32::Graphics::Direct3D11::D3D11_FILTER,
    max_aniso: u32,
) -> Result<ID3D11SamplerState, String> {
    let desc = D3D11_SAMPLER_DESC {
        Filter: filter,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        MipLODBias: 0.0,
        MaxAnisotropy: max_aniso,
        ComparisonFunc: D3D11_COMPARISON_ALWAYS,
        BorderColor: [0.0, 0.0, 0.0, 1.0],
        MinLOD: 0.0,
        MaxLOD: f32::MAX,
    };
    let mut sampler = None;
    unsafe { device.CreateSamplerState(&desc, Some(&mut sampler)) }
        .map_err(|e| format!("CreateSamplerState gagal: {e}"))?;
    sampler.ok_or_else(|| "CreateSamplerState mengembalikan None".to_string())
}

fn create_rasterizer(device: &ID3D11Device) -> Result<ID3D11RasterizerState, String> {
    let desc = D3D11_RASTERIZER_DESC {
        FillMode: D3D11_FILL_SOLID,
        CullMode: D3D11_CULL_NONE,
        FrontCounterClockwise: false.into(),
        DepthBias: 0,
        DepthBiasClamp: 0.0,
        SlopeScaledDepthBias: 0.0,
        DepthClipEnable: false.into(),
        ScissorEnable: false.into(),
        MultisampleEnable: false.into(),
        AntialiasedLineEnable: false.into(),
    };
    let mut rs = None;
    unsafe { device.CreateRasterizerState(&desc, Some(&mut rs)) }
        .map_err(|e| format!("CreateRasterizerState gagal: {e}"))?;
    rs.ok_or_else(|| "CreateRasterizerState mengembalikan None".to_string())
}

unsafe fn set_viewport(context: &ID3D11DeviceContext, width: u32, height: u32) {
    let vp = D3D11_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: width as f32,
        Height: height as f32,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    };
    unsafe {
        context.RSSetViewports(Some(&[vp]));
    }
}

pub fn run_self_check(cfg: &AppConfig) -> Result<(), String> {
    crate::log_info!("=== SELF-CHECK ===");
    crate::log_info!(
        "Config valid: kind={:?}, scale={:?}, filter={:?}, fps={:?}, muted={}, path={}",
        cfg.kind,
        cfg.scale_mode,
        cfg.scaling_filter,
        cfg.fps_mode,
        cfg.muted,
        cfg.path
            .as_deref()
            .map(Path::to_string_lossy)
            .unwrap_or_default()
    );

    let (device, _ctx) = create_d3d11_device_with_mt()?;
    let mt: ID3D11Multithread = device
        .cast()
        .map_err(|e| format!("ID3D11Multithread check gagal: {e}"))?;
    let mt_ok = unsafe { mt.GetMultithreadProtected() }.as_bool();
    crate::log_info!(
        "D3D11 hardware device OK | feature_level={:?} | multithread_protected={}",
        unsafe { device.GetFeatureLevel() },
        mt_ok
    );

    // Uji kompilasi shader default bawaan
    let _ = ShaderBackend::new_default(&device)?;
    crate::log_info!("Shader bawaan (assets/default.hlsl) berhasil dikompilasi (ps_5_0)");

    // Uji kompilasi shader gambar statis (VS + PS)
    image_backend::compile_shaders_for_self_check()?;
    crate::log_info!("Shader gambar (image_vs.hlsl & image_ps.hlsl) berhasil dikompilasi (vs_5_0/ps_5_0)");

    // Uji kompilasi shader video (VS + PS, termasuk Catmull-Rom/Bilinear/NV12/P010)
    video_backend::compile_shaders_for_self_check()?;
    crate::log_info!("Shader video (video_vs.hlsl & video_ps.hlsl) berhasil dikompilasi (vs_5_0/ps_5_0)");

    // Uji Media Foundation startup
    let _mf = MfGuard::startup()?;
    crate::log_info!("Media Foundation MFStartup OK");

    // Uji deteksi Progman / WorkerW
    let target = crate::desktop::discover_desktop_target()?;
    crate::log_info!(
        "Desktop target terdeteksi: {} (Progman=0x{:X}, WorkerW=0x{:X})",
        target.layout.as_str(),
        target.progman.0 as usize,
        target.worker_w.0 as usize
    );

    let monitors = crate::desktop::enumerate_monitors();
    crate::log_info!("Jumlah monitor terdeteksi: {}", monitors.len());
    for (i, m) in monitors.iter().enumerate() {
        crate::log_info!(
            "  Monitor[{}] {}x{} @ {} DPI ({}%)",
            i,
            m.width(),
            m.height(),
            m.dpi_x,
            m.scale_percent()
        );
    }

    crate::log_info!("=== SELF-CHECK SELESAI: SEMUA KOMPONEN OK ===");
    Ok(())
}
