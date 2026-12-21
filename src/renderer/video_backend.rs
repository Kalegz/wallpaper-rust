use crate::config::{FpsMode, ScaleMode, ScalingFilter};
use crate::renderer::scaling::{
    DisplayAperture, HLSL_BICUBIC_HELPERS, compute_quad_placement, format_duration_100ns,
    parse_aspect_ratio, parse_rational_fps,
};
use crate::renderer::shader_backend::compile_hlsl;
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, D3D11_SRV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC,
    D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11CreateDevice,
    ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11PixelShader,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType,
    IMFSample, IMFSourceReader, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_GEOMETRIC_APERTURE,
    MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_ROTATION, MF_MT_YUV_MATRIX, MF_PD_DURATION,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_D3D_MANAGER, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_STREAMTICK, MF_VERSION, MFAudioFormat_Float,
    MFCreateAttributes, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateSourceReaderFromURL,
    MFMediaType_Audio, MFMediaType_Video, MFNominalRange_0_255, MFNominalRange_16_235,
    MFNominalRange_Normal, MFNominalRange_Wide, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
    MFVideoArea, MFVideoFormat_NV12, MFVideoFormat_P010, MFVideoTransferMatrix_BT601,
    MFVideoTransferMatrix_BT709, MFVideoTransferMatrix_BT2020_10, MFVideoTransferMatrix_BT2020_12,
    MFVideoTransferMatrix_SMPTE240M,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0, PropVariantClear,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Variant::VT_I8;
use windows::core::{GUID, HSTRING, Interface, s};

const VIDEO_VS_HLSL: &str = r#"
cbuffer VideoCB : register(b0)
{
    float4 ndcRect;
    float4 uvClamp;
    float4 uvClampChroma;
    float4 cornerUV[4];
    float4 texSizes;     // xy = Y size, zw = UV size
    float4 rangeParams;  // x = y_offset, y = y_scale, z = uv_offset, w = uv_scale
    float4 matrixCoefs;  // x = r_v, y = g_u, z = g_v, w = b_u
    uint   filterMode;   // 0 = exact 1:1 luma, 1 = bicubic, 2 = bilinear
    float3 _pad;
};

struct VSOut
{
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut VSMain(uint id : SV_VertexID)
{
    VSOut o;
    float x = (id & 1u) ? ndcRect.z : ndcRect.x;
    float y = (id & 2u) ? ndcRect.w : ndcRect.y;
    o.pos = float4(x, y, 0.0, 1.0);
    o.uv = cornerUV[id].xy;
    return o;
}
"#;

fn build_video_ps_hlsl() -> String {
    format!(
        r#"
Texture2D<float>  texY  : register(t0);
Texture2D<float2> texUV : register(t1);
SamplerState sampLinear : register(s0);
SamplerState sampPoint  : register(s1);

cbuffer VideoCB : register(b0)
{{
    float4 ndcRect;
    float4 uvClamp;
    float4 uvClampChroma;
    float4 cornerUV[4];
    float4 texSizes;
    float4 rangeParams;
    float4 matrixCoefs;
    uint   filterMode;
    float3 _pad;
}};

struct VSOut
{{
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
}};

{bicubic}

float4 PSMain(VSOut input) : SV_Target
{{
    float ySample;
    float2 uvSample;

    if (filterMode == 0u)
    {{
        // 1:1 Native luma tanpa interpolasi blur, chroma bilinear halus.
        // Batasi indeks piksel ke aperture aktif (bukan seluruh coded buffer)
        // supaya padding macroblock (mis. 1920x1088 -> 1920x1080) tidak bocor.
        int2 yMin = int2(round(uvClamp.xy * texSizes.xy - 0.5));
        int2 yMax = int2(round(uvClamp.zw * texSizes.xy - 0.5));
        int2 yp = clamp(int2(floor(input.uv * texSizes.xy)), yMin, yMax);
        ySample = texY.Load(int3(yp, 0));
        uvSample = texUV.SampleLevel(sampLinear, clamp(input.uv, uvClampChroma.xy, uvClampChroma.zw), 0).xy;
    }}
    else if (filterMode == 1u)
    {{
        // Tajam: Bicubic Catmull-Rom pada Y dan UV dengan aperture clamp
        ySample = sample_catmull_rom_r(texY, sampLinear, input.uv, texSizes.xy, uvClamp);
        uvSample = sample_catmull_rom_rg(texUV, sampLinear, input.uv, texSizes.zw, uvClampChroma);
    }}
    else
    {{
        // Standar: Bilinear (filterMode == 2 atau fallback aman)
        ySample = texY.SampleLevel(sampLinear, clamp(input.uv, uvClamp.xy, uvClamp.zw), 0).x;
        uvSample = texUV.SampleLevel(sampLinear, clamp(input.uv, uvClampChroma.xy, uvClampChroma.zw), 0).xy;
    }}

    float y = (ySample - rangeParams.x) * rangeParams.y;
    float u = (uvSample.x - rangeParams.z) * rangeParams.w;
    float v = (uvSample.y - rangeParams.z) * rangeParams.w;

    float r = y + matrixCoefs.x * v;
    float g = y - matrixCoefs.y * u - matrixCoefs.z * v;
    float b = y + matrixCoefs.w * u;

    return float4(saturate(float3(r, g, b)), 1.0);
}}
"#,
        bicubic = HLSL_BICUBIC_HELPERS
    )
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VideoCB {
    ndc_rect: [f32; 4],
    uv_clamp: [f32; 4],
    uv_clamp_chroma: [f32; 4],
    corner_uv: [[f32; 4]; 4],
    tex_sizes: [f32; 4],
    range_params: [f32; 4],
    matrix_coefs: [f32; 4],
    filter_mode: u32,
    _pad: [f32; 3],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoPixelFormat {
    Nv12,
    P010,
}

impl VideoPixelFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            VideoPixelFormat::Nv12 => "NV12 (8-bit 4:2:0)",
            VideoPixelFormat::P010 => "P010 (10-bit 4:2:0)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvMatrix {
    Bt601,
    Bt709,
    Bt2020,
    Smpte240M,
    Unknown,
}

impl YuvMatrix {
    pub fn as_str(self) -> &'static str {
        match self {
            YuvMatrix::Bt601 => "BT.601",
            YuvMatrix::Bt709 => "BT.709",
            YuvMatrix::Bt2020 => "BT.2020",
            YuvMatrix::Smpte240M => "SMPTE 240M",
            YuvMatrix::Unknown => "Unknown",
        }
    }

    pub fn color_coefficients(self, display_height: u32) -> [f32; 4] {
        let effective = match self {
            YuvMatrix::Unknown => {
                if display_height >= 720 {
                    YuvMatrix::Bt709
                } else {
                    YuvMatrix::Bt601
                }
            }
            other => other,
        };
        let (kr, kb) = match effective {
            YuvMatrix::Bt601 => (0.299_f32, 0.114_f32),
            YuvMatrix::Bt709 => (0.2126_f32, 0.0722_f32),
            YuvMatrix::Bt2020 => (0.2627_f32, 0.0593_f32),
            YuvMatrix::Smpte240M => (0.212_f32, 0.087_f32),
            YuvMatrix::Unknown => (0.2126_f32, 0.0722_f32),
        };
        let kg = 1.0 - kr - kb;
        let r_v = 2.0 * (1.0 - kr);
        let g_u = 2.0 * kb * (1.0 - kb) / kg;
        let g_v = 2.0 * kr * (1.0 - kr) / kg;
        let b_u = 2.0 * (1.0 - kb);
        [r_v, g_u, g_v, b_u]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NominalRange {
    Limited,
    Full,
    Unknown,
}

impl NominalRange {
    pub fn as_str(self) -> &'static str {
        match self {
            NominalRange::Limited => "Limited (16-235)",
            NominalRange::Full => "Full (0-255)",
            NominalRange::Unknown => "Unknown (default Limited)",
        }
    }

    pub fn range_params(self, fmt: VideoPixelFormat) -> [f32; 4] {
        let is_full = matches!(self, NominalRange::Full);
        match fmt {
            VideoPixelFormat::Nv12 => {
                if is_full {
                    [0.0, 1.0, 128.0 / 255.0, 1.0]
                } else {
                    [
                        16.0 / 255.0,
                        255.0 / (235.0 - 16.0),
                        128.0 / 255.0,
                        255.0 / (240.0 - 16.0),
                    ]
                }
            }
            VideoPixelFormat::P010 => {
                if is_full {
                    [
                        0.0,
                        65535.0 / ((1023u32 << 6) as f32),
                        ((512u32 << 6) as f32) / 65535.0,
                        65535.0 / ((1023u32 << 6) as f32),
                    ]
                } else {
                    [
                        ((64u32 << 6) as f32) / 65535.0,
                        65535.0 / (((940u32 - 64u32) << 6) as f32),
                        ((512u32 << 6) as f32) / 65535.0,
                        65535.0 / (((960u32 - 64u32) << 6) as f32),
                    ]
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct VideoMetadata {
    pub path: PathBuf,
    pub codec: String,
    pub coded_width: u32,
    pub coded_height: u32,
    pub aperture: DisplayAperture,
    pub fps_num: u32,
    pub fps_den: u32,
    pub fps: Option<f64>,
    pub pixel_format: VideoPixelFormat,
    pub yuv_matrix: YuvMatrix,
    pub nominal_range: NominalRange,
    pub duration_100ns: i64,
    pub has_audio: bool,
    pub hw_d3d11_decode: bool,
}

/// Kompilasi seluruh shader video (VS + PS) tanpa memerlukan file video atau Media Foundation.
/// Dipakai oleh `--self-check` untuk mencegah regresi error kompilasi HLSL.
pub fn compile_shaders_for_self_check() -> Result<(), String> {
    let _ = compile_hlsl(VIDEO_VS_HLSL, "video_vs.hlsl", s!("VSMain"), s!("vs_5_0"))?;
    let ps_src = build_video_ps_hlsl();
    let _ = compile_hlsl(&ps_src, "video_ps.hlsl", s!("PSMain"), s!("ps_5_0"))?;
    Ok(())
}

pub struct MfGuard;

impl MfGuard {
    pub fn startup() -> Result<Self, String> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
            .map_err(|e| format!("MFStartup gagal: {e}"))?;
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

fn unpack_u64(val: u64) -> (u32, u32) {
    let hi = (val >> 32) as u32;
    let lo = (val & 0xFFFF_FFFF) as u32;
    (hi, lo)
}

fn propvar_i64(value: i64) -> PROPVARIANT {
    PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_I8,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 { hVal: value },
            }),
        },
    }
}

fn codec_name_from_guid(guid: GUID) -> String {
    let fourcc = guid.data1.to_le_bytes();
    let is_ascii_fourcc = fourcc
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b' ' || *b == b'_');
    let fcc_str = if is_ascii_fourcc {
        String::from_utf8_lossy(&fourcc).trim().to_string()
    } else {
        format!("{:08X}", guid.data1)
    };

    match fcc_str.as_str() {
        "H264" | "h264" | "AVC1" | "avc1" => "H.264 / AVC".to_string(),
        "HEVC" | "hevc" | "H265" | "h265" | "HVC1" | "hvc1" => "HEVC / H.265".to_string(),
        "VP90" | "VP09" => "VP9".to_string(),
        "VP80" => "VP8".to_string(),
        "AV01" => "AV1".to_string(),
        "WMV3" => "WMV3 (Windows Media Video 9)".to_string(),
        "WVC1" => "VC-1".to_string(),
        "MP4V" => "MPEG-4 Part 2".to_string(),
        _ => format!("{fcc_str} ({guid:?})"),
    }
}

fn read_video_area(mt: &IMFMediaType, key: &GUID) -> Option<MFVideoArea> {
    let mut buf = vec![0u8; std::mem::size_of::<MFVideoArea>()];
    let mut size = 0u32;
    let res = unsafe { mt.GetBlob(key, &mut buf, Some(&mut size)) };
    if res.is_ok() && size as usize == std::mem::size_of::<MFVideoArea>() {
        let area = unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const MFVideoArea) };
        Some(area)
    } else {
        None
    }
}

fn read_yuv_matrix(mt: &IMFMediaType) -> YuvMatrix {
    match unsafe { mt.GetUINT32(&MF_MT_YUV_MATRIX) } {
        Ok(v) if v == MFVideoTransferMatrix_BT601.0 as u32 => YuvMatrix::Bt601,
        Ok(v) if v == MFVideoTransferMatrix_BT709.0 as u32 => YuvMatrix::Bt709,
        Ok(v)
            if v == MFVideoTransferMatrix_BT2020_10.0 as u32
                || v == MFVideoTransferMatrix_BT2020_12.0 as u32 =>
        {
            YuvMatrix::Bt2020
        }
        Ok(v) if v == MFVideoTransferMatrix_SMPTE240M.0 as u32 => YuvMatrix::Smpte240M,
        _ => YuvMatrix::Unknown,
    }
}

fn read_nominal_range(mt: &IMFMediaType) -> NominalRange {
    match unsafe { mt.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE) } {
        Ok(v) if v == MFNominalRange_0_255.0 as u32 || v == MFNominalRange_Normal.0 as u32 => {
            NominalRange::Full
        }
        Ok(v) if v == MFNominalRange_16_235.0 as u32 || v == MFNominalRange_Wide.0 as u32 => {
            NominalRange::Limited
        }
        _ => NominalRange::Unknown,
    }
}

fn extract_metadata(
    path: &Path,
    native_mt: &IMFMediaType,
    current_mt: &IMFMediaType,
    pixel_format: VideoPixelFormat,
    duration_100ns: i64,
    has_audio: bool,
    hw_d3d11_decode: bool,
) -> VideoMetadata {
    let codec = unsafe { native_mt.GetGUID(&MF_MT_SUBTYPE) }
        .map(codec_name_from_guid)
        .unwrap_or_else(|_| "Unknown".to_string());

    let (coded_w, coded_h) = unsafe { current_mt.GetUINT64(&MF_MT_FRAME_SIZE) }
        .or_else(|_| unsafe { native_mt.GetUINT64(&MF_MT_FRAME_SIZE) })
        .map(unpack_u64)
        .unwrap_or((1920, 1080));

    let area = read_video_area(current_mt, &MF_MT_MINIMUM_DISPLAY_APERTURE)
        .or_else(|| read_video_area(current_mt, &MF_MT_GEOMETRIC_APERTURE))
        .or_else(|| read_video_area(native_mt, &MF_MT_MINIMUM_DISPLAY_APERTURE))
        .or_else(|| read_video_area(native_mt, &MF_MT_GEOMETRIC_APERTURE));

    let (offset_x, offset_y, crop_w, crop_h) = if let Some(a) = area {
        let ox = (a.OffsetX.value.max(0) as u32).min(coded_w.saturating_sub(1));
        let oy = (a.OffsetY.value.max(0) as u32).min(coded_h.saturating_sub(1));
        let cw = (a.Area.cx.max(1) as u32).min(coded_w.saturating_sub(ox).max(1));
        let ch = (a.Area.cy.max(1) as u32).min(coded_h.saturating_sub(oy).max(1));
        (ox, oy, cw, ch)
    } else {
        (0, 0, coded_w.max(1), coded_h.max(1))
    };

    let (par_num, par_den) = unsafe { current_mt.GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO) }
        .or_else(|_| unsafe { native_mt.GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO) })
        .map(unpack_u64)
        .map(|(n, d)| parse_aspect_ratio(n, d))
        .unwrap_or((1, 1));

    let rotation_deg = unsafe { current_mt.GetUINT32(&MF_MT_VIDEO_ROTATION) }
        .or_else(|_| unsafe { native_mt.GetUINT32(&MF_MT_VIDEO_ROTATION) })
        .unwrap_or(0);

    let (fps_num, fps_den) = unsafe { current_mt.GetUINT64(&MF_MT_FRAME_RATE) }
        .or_else(|_| unsafe { native_mt.GetUINT64(&MF_MT_FRAME_RATE) })
        .map(unpack_u64)
        .unwrap_or((30, 1));

    let fps = parse_rational_fps(fps_num, fps_den);

    let mut yuv_matrix = read_yuv_matrix(current_mt);
    if yuv_matrix == YuvMatrix::Unknown {
        yuv_matrix = read_yuv_matrix(native_mt);
    }

    let mut nominal_range = read_nominal_range(current_mt);
    if nominal_range == NominalRange::Unknown {
        nominal_range = read_nominal_range(native_mt);
    }

    VideoMetadata {
        path: path.to_path_buf(),
        codec,
        coded_width: coded_w.max(1),
        coded_height: coded_h.max(1),
        aperture: DisplayAperture {
            coded_width: coded_w.max(1),
            coded_height: coded_h.max(1),
            offset_x,
            offset_y,
            crop_width: crop_w,
            crop_height: crop_h,
            par_num,
            par_den,
            rotation_deg,
        },
        fps_num,
        fps_den,
        fps,
        pixel_format,
        yuv_matrix,
        nominal_range,
        duration_100ns,
        has_audio,
        hw_d3d11_decode,
    }
}

fn create_source_reader(
    path: &Path,
    device: Option<&ID3D11Device>,
) -> Result<(IMFSourceReader, Option<IMFDXGIDeviceManager>), String> {
    let mut attrs: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs, 4) }
        .map_err(|e| format!("MFCreateAttributes gagal: {e}"))?;
    let attrs = attrs.ok_or_else(|| "MFCreateAttributes mengembalikan None".to_string())?;

    unsafe {
        attrs
            .SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)
            .map_err(|e| format!("SetUINT32 HARDWARE_TRANSFORMS gagal: {e}"))?;
    }

    let mut dxgi_manager_out: Option<IMFDXGIDeviceManager> = None;
    if let Some(dev) = device {
        let mut reset_token = 0u32;
        let mut manager: Option<IMFDXGIDeviceManager> = None;
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager) }
            .map_err(|e| format!("MFCreateDXGIDeviceManager gagal: {e}"))?;
        if let Some(mgr) = manager {
            unsafe { mgr.ResetDevice(dev, reset_token) }
                .map_err(|e| format!("IMFDXGIDeviceManager::ResetDevice gagal: {e}"))?;
            unsafe { attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &mgr) }
                .map_err(|e| format!("SetUnknown D3D_MANAGER gagal: {e}"))?;
            dxgi_manager_out = Some(mgr);
        }
    }

    let url = HSTRING::from(path.as_os_str());
    let reader = unsafe { MFCreateSourceReaderFromURL(&url, &attrs) }.map_err(|e| {
        format!(
            "MFCreateSourceReaderFromURL gagal untuk {} (HRESULT: {:?}): {e}. \
             Pastikan file tidak rusak dan codec Windows (mis. HEVC/VP9/AV1 Video Extensions) tersedia.",
            path.display(),
            e.code()
        )
    })?;

    Ok((reader, dxgi_manager_out))
}

fn negotiate_video_output(
    reader: &IMFSourceReader,
) -> Result<(IMFMediaType, IMFMediaType, VideoPixelFormat), String> {
    let native_mt = unsafe {
        reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)
    }
    .map_err(|e| format!("Tidak ditemukan stream video valid (HRESULT {:?}): {e}", e.code()))?;

    let native_subtype = unsafe { native_mt.GetGUID(&MF_MT_SUBTYPE) }.ok();
    let prefer_10bit = native_subtype == Some(MFVideoFormat_P010);

    let candidates = if prefer_10bit {
        [
            (MFVideoFormat_P010, VideoPixelFormat::P010),
            (MFVideoFormat_NV12, VideoPixelFormat::Nv12),
        ]
    } else {
        [
            (MFVideoFormat_NV12, VideoPixelFormat::Nv12),
            (MFVideoFormat_P010, VideoPixelFormat::P010),
        ]
    };

    let mut chosen_fmt = None;
    let mut last_err = None;

    for (subtype, pfmt) in candidates {
        let out_mt = unsafe { MFCreateMediaType() }
            .map_err(|e| format!("MFCreateMediaType gagal: {e}"))?;
        unsafe {
            out_mt
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("SetGUID MAJOR_TYPE gagal: {e}"))?;
            out_mt
                .SetGUID(&MF_MT_SUBTYPE, &subtype)
                .map_err(|e| format!("SetGUID SUBTYPE gagal: {e}"))?;
        }
        match unsafe {
            reader.SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                None,
                &out_mt,
            )
        } {
            Ok(()) => {
                chosen_fmt = Some(pfmt);
                break;
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
    }

    let pixel_format = chosen_fmt.ok_or_else(|| {
        let e = last_err.unwrap();
        format!(
            "Decoder Media Foundation gagal menegosiasikan NV12/P010 (HRESULT {:?}): {e}",
            e.code()
        )
    })?;

    let current_mt = unsafe {
        reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
    }
    .map_err(|e| format!("GetCurrentMediaType gagal: {e}"))?;

    Ok((native_mt, current_mt, pixel_format))
}

fn query_duration_100ns(reader: &IMFSourceReader) -> i64 {
    unsafe {
        if let Ok(mut pv) = reader.GetPresentationAttribute(
            windows::Win32::Media::MediaFoundation::MF_SOURCE_READER_MEDIASOURCE.0 as u32,
            &MF_PD_DURATION,
        ) {
            let dur = pv.Anonymous.Anonymous.Anonymous.uhVal as i64;
            let _ = PropVariantClear(&mut pv);
            return dur;
        }
    }
    0
}

pub fn probe_video_metadata(path: &Path) -> Result<VideoMetadata, String> {
    if !path.exists() {
        return Err(format!("File video tidak ditemukan: {}", path.display()));
    }
    let _mf = MfGuard::startup()?;

    // Buat device D3D11 sementara dengan video support untuk menguji hardware D3D11 decode
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut temp_device: Option<ID3D11Device> = None;
    let dev_res = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut temp_device),
            None,
            None,
        )
    };
    if let Err(e) = dev_res {
        crate::log_warn!("D3D11CreateDevice probe gagal, lanjut tanpa D3D manager: {e}");
    }
    if let Some(ref dev) = temp_device
        && let Ok(mt) = dev.cast::<ID3D11Multithread>()
    {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }

    let (reader, _mgr) = create_source_reader(path, temp_device.as_ref())?;
    let (native_mt, mut current_mt, pixel_format) = negotiate_video_output(&reader)?;
    let duration_100ns = query_duration_100ns(&reader);
    let has_audio = unsafe {
        reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, 0)
    }
    .is_ok();

    // Baca 1 sample video untuk mendeteksi hardware D3D11 decode & aperture aktual decoder
    let mut hw_d3d11_decode = false;
    for _ in 0..4 {
        let mut flags = 0u32;
        let mut sample: Option<IMFSample> = None;
        let r = unsafe {
            reader.ReadSample(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                0,
                None,
                Some(&mut flags),
                None,
                Some(&mut sample),
            )
        };
        if r.is_err() {
            break;
        }
        if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0
            && let Ok(updated) =
                unsafe { reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32) }
        {
            current_mt = updated;
        }
        if let Some(samp) = sample {
            if let Ok(buf) = unsafe { samp.GetBufferByIndex(0) }
                && buf.cast::<IMFDXGIBuffer>().is_ok()
            {
                hw_d3d11_decode = true;
            }
            break;
        }
        if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            break;
        }
    }

    Ok(extract_metadata(
        path,
        &native_mt,
        &current_mt,
        pixel_format,
        duration_100ns,
        has_audio,
        hw_d3d11_decode,
    ))
}

pub fn log_video_probe_report(meta: &VideoMetadata) {
    let (ew, eh) = meta.aperture.effective_display_size();
    crate::log_info!("=== VIDEO PROBE: {} ===", meta.path.display());
    crate::log_info!("  Codec            : {}", meta.codec);
    crate::log_info!(
        "  Decoded Buffer   : {}x{}",
        meta.coded_width,
        meta.coded_height
    );
    crate::log_info!(
        "  Display Aperture : offset=({}, {}), crop={}x{}, effective={}x{}",
        meta.aperture.offset_x,
        meta.aperture.offset_y,
        meta.aperture.crop_width,
        meta.aperture.crop_height,
        ew,
        eh
    );
    crate::log_info!(
        "  Pixel Aspect     : {}:{}",
        meta.aperture.par_num,
        meta.aperture.par_den
    );
    crate::log_info!("  Rotasi           : {} deg", meta.aperture.rotation_deg);
    crate::log_info!(
        "  Frame Rate       : {}/{} ({})",
        meta.fps_num,
        meta.fps_den,
        meta.fps
            .map(|f| format!("{f:.3} fps"))
            .unwrap_or_else(|| "Unknown".to_string())
    );
    crate::log_info!("  Pixel Format     : {}", meta.pixel_format.as_str());
    crate::log_info!("  YUV Matrix       : {}", meta.yuv_matrix.as_str());
    crate::log_info!("  Nominal Range    : {}", meta.nominal_range.as_str());
    crate::log_info!(
        "  Durasi           : {} ({} * 100ns)",
        format_duration_100ns(meta.duration_100ns),
        meta.duration_100ns
    );
    crate::log_info!("  Audio Track      : {}", meta.has_audio);
    crate::log_info!("  HW D3D11 Decode  : {}", meta.hw_d3d11_decode);
    crate::log_info!("=== END VIDEO PROBE ===");
}

struct WasapiAudio {
    client: IAudioClient,
    render_client: IAudioRenderClient,
    buffer_frame_count: u32,
    bytes_per_frame: u32,
    started: bool,
}

impl WasapiAudio {
    fn try_new(reader: &IMFSourceReader) -> Option<Self> {
        let audio_mt = unsafe { MFCreateMediaType() }.ok()?;
        unsafe {
            audio_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).ok()?;
            audio_mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float).ok()?;
            reader
                .SetCurrentMediaType(
                    MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                    None,
                    &audio_mt,
                )
                .ok()?;
        }
        let actual_mt = unsafe {
            reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32)
        }
        .ok()?;

        let channels = unsafe {
            actual_mt.GetUINT32(&windows::Win32::Media::MediaFoundation::MF_MT_AUDIO_NUM_CHANNELS)
        }
        .unwrap_or(2) as u16;
        let sample_rate = unsafe {
            actual_mt.GetUINT32(
                &windows::Win32::Media::MediaFoundation::MF_MT_AUDIO_SAMPLES_PER_SECOND,
            )
        }
        .unwrap_or(48000);

        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.ok()?;
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.ok()?;

        let mix_ptr = unsafe { client.GetMixFormat() }.ok()?;
        if !mix_ptr.is_null() {
            unsafe { CoTaskMemFree(Some(mix_ptr as *const _)) };
        }

        let block_align = channels * 4;
        let wfx = WAVEFORMATEX {
            wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
            nChannels: channels,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: sample_rate * block_align as u32,
            nBlockAlign: block_align,
            wBitsPerSample: 32,
            cbSize: 0,
        };

        let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        // 500ms buffer
        unsafe {
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    5_000_000,
                    0,
                    &wfx,
                    None,
                )
                .ok()?;
        }

        let buffer_frame_count = unsafe { client.GetBufferSize() }.ok()?;
        let render_client: IAudioRenderClient = unsafe { client.GetService() }.ok()?;

        Some(Self {
            client,
            render_client,
            buffer_frame_count,
            bytes_per_frame: block_align as u32,
            started: false,
        })
    }

    fn write_sample(&mut self, sample: &IMFSample) {
        let Ok(buf) = (unsafe { sample.ConvertToContiguousBuffer() }) else {
            return;
        };
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut len: u32 = 0;
        if unsafe { buf.Lock(&mut ptr, None, Some(&mut len)) }.is_err() || ptr.is_null() || len == 0 {
            return;
        }
        let data = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
        let total_frames = (len / self.bytes_per_frame) as usize;
        let mut offset_frames = 0usize;

        while offset_frames < total_frames {
            let padding = unsafe { self.client.GetCurrentPadding() }.unwrap_or(self.buffer_frame_count);
            let avail = self.buffer_frame_count.saturating_sub(padding) as usize;
            if avail == 0 {
                break;
            }
            let chunk = (total_frames - offset_frames).min(avail);
            if let Ok(dst_ptr) = unsafe { self.render_client.GetBuffer(chunk as u32) } {
                let byte_count = chunk * self.bytes_per_frame as usize;
                let src_start = offset_frames * self.bytes_per_frame as usize;
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        data[src_start..src_start + byte_count].as_ptr(),
                        dst_ptr,
                        byte_count,
                    );
                    let _ = self.render_client.ReleaseBuffer(chunk as u32, 0);
                }
            } else {
                break;
            }
            offset_frames += chunk;
        }

        unsafe {
            let _ = buf.Unlock();
        }
        if !self.started && unsafe { self.client.Start() }.is_ok() {
            self.started = true;
        }
    }

    fn stop_and_reset(&mut self) {
        if self.started {
            unsafe {
                let _ = self.client.Stop();
                let _ = self.client.Reset();
            }
            self.started = false;
        }
    }
}

impl Drop for WasapiAudio {
    fn drop(&mut self) {
        self.stop_and_reset();
    }
}

enum FrameTextures {
    None,
    GpuPlanar {
        width: u32,
        height: u32,
        format: VideoPixelFormat,
        tex: ID3D11Texture2D,
        y_srv: ID3D11ShaderResourceView,
        uv_srv: ID3D11ShaderResourceView,
    },
    CpuSplit {
        width: u32,
        height: u32,
        format: VideoPixelFormat,
        y_tex: ID3D11Texture2D,
        uv_tex: ID3D11Texture2D,
        y_srv: ID3D11ShaderResourceView,
        uv_srv: ID3D11ShaderResourceView,
    },
}

pub struct VideoBackend {
    pub metadata: VideoMetadata,
    _mf: MfGuard,
    _dxgi_manager: Option<IMFDXGIDeviceManager>,
    reader: IMFSourceReader,
    native_mt: IMFMediaType,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cbuffer: ID3D11Buffer,
    textures: FrameTextures,
    has_frame: bool,
    qpc_freq: i64,
    playback_origin_qpc: i64,
    first_sample_pts_100ns: Option<i64>,
    last_presented_qpc: i64,
    next_due_qpc: i64,
    muted: bool,
    audio: Option<WasapiAudio>,
    logged_decode_path: bool,
}

impl VideoBackend {
    pub fn open(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        path: &Path,
        muted: bool,
    ) -> Result<Self, String> {
        let mf = MfGuard::startup()?;
        let (reader, dxgi_manager) = create_source_reader(path, Some(device))?;
        let (native_mt, current_mt, pixel_format) = negotiate_video_output(&reader)?;
        let duration_100ns = query_duration_100ns(&reader);
        let has_audio = unsafe {
            reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, 0)
        }
        .is_ok();

        let metadata = extract_metadata(
            path,
            &native_mt,
            &current_mt,
            pixel_format,
            duration_100ns,
            has_audio,
            dxgi_manager.is_some(),
        );

        let vs_blob = compile_hlsl(VIDEO_VS_HLSL, "video_vs.hlsl", s!("VSMain"), s!("vs_5_0"))?;
        let ps_src = build_video_ps_hlsl();
        let ps_blob = compile_hlsl(&ps_src, "video_ps.hlsl", s!("PSMain"), s!("ps_5_0"))?;

        let vs = unsafe {
            let mut out = None;
            let bytes = std::slice::from_raw_parts(
                vs_blob.GetBufferPointer() as *const u8,
                vs_blob.GetBufferSize(),
            );
            device
                .CreateVertexShader(bytes, None, Some(&mut out))
                .map_err(|e| format!("CreateVertexShader video gagal: {e}"))?;
            out.ok_or_else(|| "Video VS None".to_string())?
        };
        let ps = unsafe {
            let mut out = None;
            let bytes = std::slice::from_raw_parts(
                ps_blob.GetBufferPointer() as *const u8,
                ps_blob.GetBufferSize(),
            );
            device
                .CreatePixelShader(bytes, None, Some(&mut out))
                .map_err(|e| format!("CreatePixelShader video gagal: {e}"))?;
            out.ok_or_else(|| "Video PS None".to_string())?
        };

        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<VideoCB>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let cbuffer = unsafe {
            let mut out = None;
            device
                .CreateBuffer(&cb_desc, None, Some(&mut out))
                .map_err(|e| format!("CreateBuffer video cbuffer gagal: {e}"))?;
            out.ok_or_else(|| "Video cbuffer None".to_string())?
        };

        let mut freq = 1i64;
        let mut now = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut freq);
            let _ = QueryPerformanceCounter(&mut now);
        }

        let audio = if !muted && has_audio {
            WasapiAudio::try_new(&reader)
        } else {
            None
        };

        let mut backend = Self {
            metadata,
            _mf: mf,
            _dxgi_manager: dxgi_manager,
            reader,
            native_mt,
            vs,
            ps,
            cbuffer,
            textures: FrameTextures::None,
            has_frame: false,
            qpc_freq: freq.max(1),
            playback_origin_qpc: now,
            first_sample_pts_100ns: None,
            last_presented_qpc: now,
            next_due_qpc: now,
            muted,
            audio,
            logged_decode_path: false,
        };

        // Decode frame pertama segera agar layar langsung terisi dan metadata decoder terverifikasi
        backend.decode_one_frame(device, context)?;
        log_video_probe_report(&backend.metadata);

        Ok(backend)
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if muted {
            if let Some(a) = self.audio.as_mut() {
                a.stop_and_reset();
            }
            self.audio = None;
        } else if self.audio.is_none() && self.metadata.has_audio {
            self.audio = WasapiAudio::try_new(&self.reader);
        }
    }

    pub fn on_resume(&mut self) {
        let mut now = 0i64;
        unsafe {
            let _ = QueryPerformanceCounter(&mut now);
        }
        // Reset anchor waktu PTS ke QPC sekarang agar frame berikutnya tidak fast-forward
        // dan frame terakhir tetap dipertahankan di swap chain (tanpa frame hitam).
        self.playback_origin_qpc = now;
        self.first_sample_pts_100ns = None;
        self.last_presented_qpc = now;
        self.next_due_qpc = now;
        crate::log_info!("Video on_resume: anchor PTS di-reset tanpa fast-forward.");
    }

    pub fn on_pause(&mut self) {
        if let Some(a) = self.audio.as_mut() {
            a.stop_and_reset();
        }
    }

    pub fn next_wait_ms(&self, fps_mode: FpsMode) -> u32 {
        let mut now = 0i64;
        unsafe {
            let _ = QueryPerformanceCounter(&mut now);
        }
        let target_qpc = if let Some(cap_fps) = fps_mode.target_fps() {
            let cap_ticks = self.qpc_freq / (cap_fps as i64).max(1);
            self.next_due_qpc.max(self.last_presented_qpc + cap_ticks)
        } else {
            self.next_due_qpc
        };

        if now >= target_qpc {
            return 0;
        }
        let diff_ms = ((target_qpc - now) * 1000) / self.qpc_freq;
        (diff_ms as u32).clamp(1, 50)
    }

    pub fn tick_and_upload(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        fps_mode: FpsMode,
    ) -> Result<bool, String> {
        let mut now = 0i64;
        unsafe {
            let _ = QueryPerformanceCounter(&mut now);
        }

        if let Some(cap_fps) = fps_mode.target_fps() {
            let cap_ticks = self.qpc_freq / (cap_fps as i64).max(1);
            if now < self.last_presented_qpc + cap_ticks {
                return Ok(false);
            }
        }
        if now < self.next_due_qpc {
            return Ok(false);
        }

        let uploaded = self.decode_one_frame(device, context)?;
        if uploaded {
            unsafe {
                let _ = QueryPerformanceCounter(&mut self.last_presented_qpc);
            }
        }
        Ok(uploaded)
    }

    fn decode_one_frame(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<bool, String> {
        // Opportunistic drain audio jika unmuted (tidak boleh mengganggu video)
        if !self.muted
            && self.audio.is_some()
        {
            for _ in 0..3 {
                let mut a_flags = 0u32;
                let mut a_sample: Option<IMFSample> = None;
                let ar = unsafe {
                    self.reader.ReadSample(
                        MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                        0,
                        None,
                        Some(&mut a_flags),
                        None,
                        Some(&mut a_sample),
                    )
                };
                if ar.is_err() {
                    break;
                }
                if let (Some(aud), Some(samp)) = (self.audio.as_mut(), a_sample.as_ref()) {
                    aud.write_sample(samp);
                } else {
                    break;
                }
            }
        }

        for _attempt in 0..8 {
            let mut flags = 0u32;
            let mut timestamp_100ns = 0i64;
            let mut sample: Option<IMFSample> = None;

            unsafe {
                self.reader.ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut timestamp_100ns),
                    Some(&mut sample),
                )
            }
            .map_err(|e| format!("ReadSample video gagal (HRESULT {:?}): {e}", e.code()))?;

            if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0
                && let Ok(updated_mt) = unsafe {
                    self.reader
                        .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
                }
            {
                let updated = extract_metadata(
                    &self.metadata.path,
                    &self.native_mt,
                    &updated_mt,
                    self.metadata.pixel_format,
                    self.metadata.duration_100ns,
                    self.metadata.has_audio,
                    self.metadata.hw_d3d11_decode,
                );
                self.metadata = updated;
            }

            if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                // Seamless loop: flush & seek ke 0 tanpa flicker
                unsafe {
                    let _ = self.reader.Flush(MF_SOURCE_READER_ALL_STREAMS.0 as u32);
                    let mut pv = propvar_i64(0);
                    self.reader
                        .SetCurrentPosition(&GUID::zeroed(), &pv)
                        .map_err(|e| format!("Loop seek ke 0 gagal: {e}"))?;
                    let _ = PropVariantClear(&mut pv);
                }
                if let Some(a) = self.audio.as_mut() {
                    a.stop_and_reset();
                }
                unsafe {
                    let _ = QueryPerformanceCounter(&mut self.playback_origin_qpc);
                }
                self.first_sample_pts_100ns = None;
                self.next_due_qpc = self.playback_origin_qpc;
                continue;
            }

            if (flags & MF_SOURCE_READERF_STREAMTICK.0 as u32) != 0 {
                continue;
            }

            if let Some(samp) = sample {
                let sample_pts = unsafe { samp.GetSampleTime() }.unwrap_or(timestamp_100ns);
                self.upload_sample(device, context, &samp)?;
                self.has_frame = true;

                let mut now = 0i64;
                unsafe {
                    let _ = QueryPerformanceCounter(&mut now);
                }

                let first_pts = match self.first_sample_pts_100ns {
                    Some(p) => p,
                    None => {
                        self.first_sample_pts_100ns = Some(sample_pts);
                        self.playback_origin_qpc = now;
                        sample_pts
                    }
                };

                let frame_step_100ns = self
                    .metadata
                    .fps
                    .map(|f| (10_000_000.0 / f).round() as i64)
                    .unwrap_or(333_333);
                let next_pts_rel = (sample_pts - first_pts).max(0) + frame_step_100ns;
                let next_qpc =
                    self.playback_origin_qpc + (next_pts_rel * self.qpc_freq) / 10_000_000;
                // Jika decoder sempat tertinggal jauh (> 250ms), re-anchor supaya tidak fast-forward liar
                if now - next_qpc > (self.qpc_freq / 4) {
                    self.playback_origin_qpc = now;
                    self.first_sample_pts_100ns = Some(sample_pts);
                    self.next_due_qpc = now + (frame_step_100ns * self.qpc_freq) / 10_000_000;
                } else {
                    self.next_due_qpc = next_qpc;
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn upload_sample(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        sample: &IMFSample,
    ) -> Result<(), String> {
        let buf: IMFMediaBuffer = unsafe { sample.GetBufferByIndex(0) }
            .map_err(|e| format!("IMFSample::GetBufferByIndex gagal: {e}"))?;

        if let Ok(dxgi_buf) = buf.cast::<IMFDXGIBuffer>() {
            let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
            unsafe { dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw) }
                .map_err(|e| format!("IMFDXGIBuffer::GetResource gagal: {e}"))?;
            let decoded_tex = unsafe { ID3D11Texture2D::from_raw(raw) };
            let subresource = unsafe { dxgi_buf.GetSubresourceIndex() }.unwrap_or(0);

            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { decoded_tex.GetDesc(&mut desc) };

            let pfmt = if desc.Format == DXGI_FORMAT_P010 {
                VideoPixelFormat::P010
            } else {
                VideoPixelFormat::Nv12
            };
            self.metadata.pixel_format = pfmt;
            self.metadata.hw_d3d11_decode = true;
            if desc.Width > 0 && desc.Height > 0 {
                self.metadata.coded_width = desc.Width;
                self.metadata.coded_height = desc.Height;
                self.metadata.aperture.coded_width = desc.Width;
                self.metadata.aperture.coded_height = desc.Height;
            }

            if !self.logged_decode_path {
                crate::log_info!(
                    "Jalur decode video aktif: Hardware D3D11 Zero-Copy ({}x{}, format={:?})",
                    desc.Width,
                    desc.Height,
                    pfmt
                );
                self.logged_decode_path = true;
            }

            self.ensure_gpu_planar_texture(device, desc.Width, desc.Height, pfmt)?;
            if let FrameTextures::GpuPlanar { ref tex, .. } = self.textures {
                unsafe {
                    context.CopySubresourceRegion(
                        tex,
                        0,
                        0,
                        0,
                        0,
                        &decoded_tex,
                        subresource,
                        None,
                    );
                }
            }
            return Ok(());
        }

        // Fallback RAM full native resolution (IMF2DBuffer atau Lock 1D)
        self.metadata.hw_d3d11_decode = false;
        let w = self.metadata.coded_width;
        let h = self.metadata.coded_height;
        let pfmt = self.metadata.pixel_format;

        if !self.logged_decode_path {
            crate::log_info!(
                "Jalur decode video aktif: Software RAM Full-Resolution Fallback ({w}x{h}, format={pfmt:?})"
            );
            self.logged_decode_path = true;
        }

        self.ensure_cpu_split_textures(device, w, h, pfmt)?;

        let bpp = match pfmt {
            VideoPixelFormat::Nv12 => 1usize,
            VideoPixelFormat::P010 => 2usize,
        };
        let y_row_bytes = (w as usize) * bpp;
        let uv_rows = (h as usize) / 2;
        let uv_row_bytes = (w as usize).div_ceil(2) * 2 * bpp;

        let (y_tex, uv_tex) = match &self.textures {
            FrameTextures::CpuSplit { y_tex, uv_tex, .. } => (y_tex.clone(), uv_tex.clone()),
            _ => unreachable!(),
        };

        if let Ok(buf2d) = buf.cast::<IMF2DBuffer>() {
            let mut scanline0: *mut u8 = std::ptr::null_mut();
            let mut pitch: i32 = 0;
            unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch) }
                .map_err(|e| format!("IMF2DBuffer::Lock2D gagal: {e}"))?;
            let pitch_u = pitch.unsigned_abs() as usize;
            let total_needed = pitch_u * (h as usize + uv_rows);
            let src = unsafe { std::slice::from_raw_parts(scanline0, total_needed) };
            let res = upload_planes_to_textures(
                context,
                &y_tex,
                &uv_tex,
                src,
                pitch_u,
                h as usize,
                y_row_bytes,
                uv_rows,
                uv_row_bytes,
            );
            unsafe {
                let _ = buf2d.Unlock2D();
            }
            return res;
        }

        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut cur_len: u32 = 0;
        unsafe { buf.Lock(&mut ptr, None, Some(&mut cur_len)) }
            .map_err(|e| format!("IMFMediaBuffer::Lock gagal: {e}"))?;
        let src = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) };
        let res = upload_planes_to_textures(
            context,
            &y_tex,
            &uv_tex,
            src,
            y_row_bytes,
            h as usize,
            y_row_bytes,
            uv_rows,
            uv_row_bytes,
        );
        unsafe {
            let _ = buf.Unlock();
        }
        res
    }

    fn ensure_gpu_planar_texture(
        &mut self,
        device: &ID3D11Device,
        width: u32,
        height: u32,
        format: VideoPixelFormat,
    ) -> Result<(), String> {
        if let FrameTextures::GpuPlanar {
            width: w,
            height: h,
            format: f,
            ..
        } = self.textures
            && w == width
            && h == height
            && f == format
        {
            return Ok(());
        }

        let (dxgi_fmt, y_fmt, uv_fmt) = match format {
            VideoPixelFormat::Nv12 => (
                DXGI_FORMAT_NV12,
                DXGI_FORMAT_R8_UNORM,
                DXGI_FORMAT_R8G8_UNORM,
            ),
            VideoPixelFormat::P010 => (
                DXGI_FORMAT_P010,
                DXGI_FORMAT_R16_UNORM,
                DXGI_FORMAT_R16G16_UNORM,
            ),
        };

        let desc = D3D11_TEXTURE2D_DESC {
            Width: width.max(2),
            Height: height.max(2),
            MipLevels: 1,
            ArraySize: 1,
            Format: dxgi_fmt,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };

        let tex = unsafe {
            let mut out = None;
            device
                .CreateTexture2D(&desc, None, Some(&mut out))
                .map_err(|e| format!("CreateTexture2D NV12/P010 gagal ({width}x{height}): {e}"))?;
            out.ok_or_else(|| "Planar tex None".to_string())?
        };

        let y_srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: y_fmt,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let uv_srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: uv_fmt,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };

        let y_srv = unsafe {
            let mut out = None;
            device
                .CreateShaderResourceView(&tex, Some(&y_srv_desc), Some(&mut out))
                .map_err(|e| format!("CreateShaderResourceView Y gagal: {e}"))?;
            out.ok_or_else(|| "Y SRV None".to_string())?
        };
        let uv_srv = unsafe {
            let mut out = None;
            device
                .CreateShaderResourceView(&tex, Some(&uv_srv_desc), Some(&mut out))
                .map_err(|e| format!("CreateShaderResourceView UV gagal: {e}"))?;
            out.ok_or_else(|| "UV SRV None".to_string())?
        };

        self.textures = FrameTextures::GpuPlanar {
            width,
            height,
            format,
            tex,
            y_srv,
            uv_srv,
        };
        Ok(())
    }

    fn ensure_cpu_split_textures(
        &mut self,
        device: &ID3D11Device,
        width: u32,
        height: u32,
        format: VideoPixelFormat,
    ) -> Result<(), String> {
        if let FrameTextures::CpuSplit {
            width: w,
            height: h,
            format: f,
            ..
        } = self.textures
            && w == width
            && h == height
            && f == format
        {
            return Ok(());
        }

        let (y_fmt, uv_fmt) = match format {
            VideoPixelFormat::Nv12 => (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM),
            VideoPixelFormat::P010 => (DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM),
        };

        let y_desc = D3D11_TEXTURE2D_DESC {
            Width: width.max(2),
            Height: height.max(2),
            MipLevels: 1,
            ArraySize: 1,
            Format: y_fmt,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
        };
        let uv_desc = D3D11_TEXTURE2D_DESC {
            Width: width.max(2).div_ceil(2),
            Height: height.max(2).div_ceil(2),
            MipLevels: 1,
            ArraySize: 1,
            Format: uv_fmt,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
        };

        let y_tex = unsafe {
            let mut out = None;
            device
                .CreateTexture2D(&y_desc, None, Some(&mut out))
                .map_err(|e| format!("CreateTexture2D CPU Y gagal: {e}"))?;
            out.ok_or_else(|| "CPU Y tex None".to_string())?
        };
        let uv_tex = unsafe {
            let mut out = None;
            device
                .CreateTexture2D(&uv_desc, None, Some(&mut out))
                .map_err(|e| format!("CreateTexture2D CPU UV gagal: {e}"))?;
            out.ok_or_else(|| "CPU UV tex None".to_string())?
        };

        let y_srv = unsafe {
            let mut out = None;
            device
                .CreateShaderResourceView(&y_tex, None, Some(&mut out))
                .map_err(|e| format!("CreateSRV CPU Y gagal: {e}"))?;
            out.ok_or_else(|| "CPU Y SRV None".to_string())?
        };
        let uv_srv = unsafe {
            let mut out = None;
            device
                .CreateShaderResourceView(&uv_tex, None, Some(&mut out))
                .map_err(|e| format!("CreateSRV CPU UV gagal: {e}"))?;
            out.ok_or_else(|| "CPU UV SRV None".to_string())?
        };

        self.textures = FrameTextures::CpuSplit {
            width,
            height,
            format,
            y_tex,
            uv_tex,
            y_srv,
            uv_srv,
        };
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &self,
        context: &ID3D11DeviceContext,
        rtv: &ID3D11RenderTargetView,
        linear_sampler: &ID3D11SamplerState,
        point_sampler: &ID3D11SamplerState,
        target_w: u32,
        target_h: u32,
        scale_mode: ScaleMode,
        scaling_filter: ScalingFilter,
    ) {
        if !self.has_frame {
            unsafe {
                context.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
            return;
        }

        let (y_srv, uv_srv, tex_w, tex_h) = match &self.textures {
            FrameTextures::GpuPlanar {
                width,
                height,
                y_srv,
                uv_srv,
                ..
            } => (y_srv, uv_srv, *width, *height),
            FrameTextures::CpuSplit {
                width,
                height,
                y_srv,
                uv_srv,
                ..
            } => (y_srv, uv_srv, *width, *height),
            FrameTextures::None => return,
        };

        let ap = self.metadata.aperture;
        let placement = compute_quad_placement(ap, target_w, target_h, scale_mode);
        let filter_mode = if placement.is_exact_1to1 {
            0
        } else if scaling_filter == ScalingFilter::Bicubic {
            1
        } else {
            2
        };

        let [au0, av0, au1, av1] = ap.aperture_uv_bounds();
        let half_u = 0.5 / tex_w.max(1) as f32;
        let half_v = 0.5 / tex_h.max(1) as f32;
        let uv_w = (tex_w.max(2) / 2) as f32;
        let uv_h = (tex_h.max(2) / 2) as f32;
        let half_cu = 0.5 / uv_w;
        let half_cv = 0.5 / uv_h;

        let cb = VideoCB {
            ndc_rect: placement.ndc_rect,
            uv_clamp: [
                au0 + half_u,
                av0 + half_v,
                (au1 - half_u).max(au0 + half_u),
                (av1 - half_v).max(av0 + half_v),
            ],
            uv_clamp_chroma: [
                au0 + half_cu,
                av0 + half_cv,
                (au1 - half_cu).max(au0 + half_cu),
                (av1 - half_cv).max(av0 + half_cv),
            ],
            corner_uv: [
                [placement.corner_uvs[0][0], placement.corner_uvs[0][1], 0.0, 0.0],
                [placement.corner_uvs[1][0], placement.corner_uvs[1][1], 0.0, 0.0],
                [placement.corner_uvs[2][0], placement.corner_uvs[2][1], 0.0, 0.0],
                [placement.corner_uvs[3][0], placement.corner_uvs[3][1], 0.0, 0.0],
            ],
            tex_sizes: [tex_w as f32, tex_h as f32, uv_w, uv_h],
            range_params: self
                .metadata
                .nominal_range
                .range_params(self.metadata.pixel_format),
            matrix_coefs: self
                .metadata
                .yuv_matrix
                .color_coefficients(self.metadata.aperture.crop_height),
            filter_mode,
            _pad: [0.0; 3],
        };

        unsafe {
            context.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            context.UpdateSubresource(
                &self.cbuffer,
                0,
                None,
                &cb as *const VideoCB as *const _,
                0,
                0,
            );
            context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            context.IASetInputLayout(None);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            context.VSSetShader(&self.vs, None);
            context.VSSetConstantBuffers(0, Some(&[Some(self.cbuffer.clone())]));
            context.PSSetShader(&self.ps, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.cbuffer.clone())]));
            context.PSSetShaderResources(
                0,
                Some(&[Some(y_srv.clone()), Some(uv_srv.clone())]),
            );
            context.PSSetSamplers(
                0,
                Some(&[Some(linear_sampler.clone()), Some(point_sampler.clone())]),
            );
            context.Draw(4, 0);
            context.PSSetShaderResources(0, Some(&[None, None]));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn upload_planes_to_textures(
    context: &ID3D11DeviceContext,
    y_tex: &ID3D11Texture2D,
    uv_tex: &ID3D11Texture2D,
    src: &[u8],
    src_pitch: usize,
    y_rows: usize,
    y_row_bytes: usize,
    uv_rows: usize,
    uv_row_bytes: usize,
) -> Result<(), String> {
    let mut mapped_y = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { context.Map(y_tex, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped_y)) }
        .map_err(|e| format!("Map Y plane gagal: {e}"))?;

    for row in 0..y_rows {
        let src_off = row * src_pitch;
        let dst_off = row * mapped_y.RowPitch as usize;
        if src_off + y_row_bytes <= src.len() {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src[src_off..].as_ptr(),
                    (mapped_y.pData as *mut u8).add(dst_off),
                    y_row_bytes,
                );
            }
        }
    }
    unsafe { context.Unmap(y_tex, 0) };

    let mut mapped_uv = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { context.Map(uv_tex, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped_uv)) }
        .map_err(|e| format!("Map UV plane gagal: {e}"))?;

    let uv_base = y_rows * src_pitch;
    for row in 0..uv_rows {
        let src_off = uv_base + row * src_pitch;
        let dst_off = row * mapped_uv.RowPitch as usize;
        if src_off + uv_row_bytes <= src.len() {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src[src_off..].as_ptr(),
                    (mapped_uv.pData as *mut u8).add(dst_off),
                    uv_row_bytes,
                );
            }
        }
    }
    unsafe { context.Unmap(uv_tex, 0) };

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_ps_uses_explicit_catmull_rom_helpers() {
        let src = build_video_ps_hlsl();
        // Regresi: helper generik `sample_catmull_rom(Texture2D, ...)` memicu
        // error X3017 saat dipanggil dengan `Texture2D<float>` / `Texture2D<float2>`.
        assert!(src.contains("sample_catmull_rom_r("));
        assert!(src.contains("sample_catmull_rom_rg("));
        assert!(!src.contains("sample_catmull_rom("));
        // Jalur 1:1 harus membatasi indeks ke aperture aktif (padding macroblock).
        assert!(src.contains("int2 yMin = int2(round(uvClamp.xy * texSizes.xy - 0.5));"));
        assert!(src.contains("int2 yMax = int2(round(uvClamp.zw * texSizes.xy - 0.5));"));
    }
}
