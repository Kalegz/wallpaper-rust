use crate::config::{ScaleMode, ScalingFilter};
use crate::renderer::scaling::{
    DisplayAperture, HLSL_BICUBIC_HELPERS, compute_quad_placement,
};
use crate::renderer::shader_backend::compile_hlsl;
use std::path::Path;
use windows::Win32::Graphics::Direct3D::{
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, D3D11_SRV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BUFFER_DESC, D3D11_RESOURCE_MISC_GENERATE_MIPS, D3D11_SHADER_RESOURCE_VIEW_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_SAMPLE_DESC,
};
use windows::core::s;

const IMAGE_VS_HLSL: &str = r#"
cbuffer QuadCB : register(b0)
{
    float4 ndcRect;      // left, top, right, bottom
    float4 uvClamp;      // uMin, vMin, uMax, vMax
    float2 cornerUV[4];  // TL, TR, BL, BR
    float2 texSize;
    uint   filterMode;   // 0 = exact 1:1, 1 = bicubic, 2 = bilinear, 3 = mip/aniso downscale
    float  _pad;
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
    o.uv = cornerUV[id];
    return o;
}
"#;

fn build_image_ps_hlsl() -> String {
    format!(
        r#"
Texture2D texColor : register(t0);
SamplerState sampLinear : register(s0);
SamplerState sampPoint  : register(s1);
SamplerState sampAniso  : register(s2);

cbuffer QuadCB : register(b0)
{{
    float4 ndcRect;
    float4 uvClamp;
    float2 cornerUV[4];
    float2 texSize;
    uint   filterMode;
    float  _pad;
}};

struct VSOut
{{
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
}};

{bicubic}

float3 linear_to_srgb(float3 c)
{{
    c = saturate(c);
    float3 lo = c * 12.92;
    float3 hi = 1.055 * pow(c, 1.0 / 2.4) - 0.055;
    return lerp(lo, hi, step(0.0031308, c));
}}

float4 PSMain(VSOut input) : SV_Target
{{
    if (filterMode == 0u)
    {{
        // Bit-exact 1:1 native sampling (SRV non-sRGB)
        int2 p = clamp(int2(floor(input.uv * texSize)), int2(0, 0), int2(texSize) - 1);
        return float4(texColor.Load(int3(p, 0)).rgb, 1.0);
    }}
    else if (filterMode == 1u)
    {{
        // Linear-light Catmull-Rom Bicubic -> encode sRGB presisi tinggi
        float4 lin = sample_catmull_rom_rgba(texColor, sampLinear, input.uv, texSize, uvClamp);
        return float4(linear_to_srgb(lin.rgb), 1.0);
    }}
    else if (filterMode == 3u)
    {{
        // Downscale ekstrem (< 0.5x): mipmap + anisotropic 16x
        float4 lin = texColor.Sample(sampAniso, clamp(input.uv, uvClamp.xy, uvClamp.zw));
        return float4(linear_to_srgb(lin.rgb), 1.0);
    }}
    else
    {{
        // Standar Bilinear
        float4 lin = texColor.SampleLevel(sampLinear, clamp(input.uv, uvClamp.xy, uvClamp.zw), 0);
        return float4(linear_to_srgb(lin.rgb), 1.0);
    }}
}}
"#,
        bicubic = HLSL_BICUBIC_HELPERS
    )
}

#[repr(C)]
#[derive(Clone, Copy)]
struct QuadCB {
    ndc_rect: [f32; 4],
    uv_clamp: [f32; 4],
    corner_uv: [[f32; 4]; 4], // HLSL array elements aligned to 16 bytes (float2 packed in float4)
    tex_size: [f32; 2],
    filter_mode: u32,
    _pad: f32,
}

pub struct ImageBackend {
    pub width: u32,
    pub height: u32,
    _texture: ID3D11Texture2D,
    srv_unorm: ID3D11ShaderResourceView,
    srv_srgb: ID3D11ShaderResourceView,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cbuffer: ID3D11Buffer,
}

/// Kompilasi seluruh shader image (VS + PS) tanpa memerlukan tekstur atau file gambar.
/// Dipakai oleh `--self-check` untuk mencegah regresi error kompilasi HLSL.
pub fn compile_shaders_for_self_check() -> Result<(), String> {
    let _ = compile_hlsl(IMAGE_VS_HLSL, "image_vs.hlsl", s!("VSMain"), s!("vs_5_0"))?;
    let ps_src = build_image_ps_hlsl();
    let _ = compile_hlsl(&ps_src, "image_ps.hlsl", s!("PSMain"), s!("ps_5_0"))?;
    Ok(())
}

impl ImageBackend {
    pub fn from_file(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        path: &Path,
    ) -> Result<Self, String> {
        let dyn_img = image::open(path)
            .map_err(|e| format!("Gagal membuka gambar {}: {e}", path.display()))?;
        let rgba = dyn_img.to_rgba8();
        let (width, height) = rgba.dimensions();

        if width == 0 || height == 0 {
            return Err("Dimensi gambar tidak valid (0)".to_string());
        }
        if width > 16384 || height > 16384 {
            return Err(format!(
                "Resolusi gambar {width}x{height} melebihi batas maksimum tekstur D3D11 (16384)"
            ));
        }

        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 0, // Generate full mip chain for extreme downscaling quality
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_TYPELESS,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
        };

        let texture = unsafe {
            let mut out = None;
            device
                .CreateTexture2D(&desc, None, Some(&mut out))
                .map_err(|e| format!("CreateTexture2D gambar gagal ({width}x{height}): {e}"))?;
            out.ok_or_else(|| "CreateTexture2D mengembalikan None".to_string())?
        };

        let row_pitch = width * 4;
        unsafe {
            context.UpdateSubresource(
                &texture,
                0,
                None,
                rgba.as_raw().as_ptr() as *const _,
                row_pitch,
                0,
            );
        }

        let srv_unorm_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let srv_srgb_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: u32::MAX,
                },
            },
        };

        let srv_unorm = unsafe {
            let mut out = None;
            device
                .CreateShaderResourceView(&texture, Some(&srv_unorm_desc), Some(&mut out))
                .map_err(|e| format!("CreateShaderResourceView UNORM gagal: {e}"))?;
            out.ok_or_else(|| "SRV UNORM None".to_string())?
        };

        let srv_srgb = unsafe {
            let mut out = None;
            device
                .CreateShaderResourceView(&texture, Some(&srv_srgb_desc), Some(&mut out))
                .map_err(|e| format!("CreateShaderResourceView sRGB gagal: {e}"))?;
            out.ok_or_else(|| "SRV sRGB None".to_string())?
        };

        unsafe {
            context.GenerateMips(&srv_srgb);
        }

        let vs_blob = compile_hlsl(IMAGE_VS_HLSL, "image_vs.hlsl", s!("VSMain"), s!("vs_5_0"))?;
        let ps_src = build_image_ps_hlsl();
        let ps_blob = compile_hlsl(&ps_src, "image_ps.hlsl", s!("PSMain"), s!("ps_5_0"))?;

        let vs = unsafe {
            let mut out = None;
            let bytes = std::slice::from_raw_parts(
                vs_blob.GetBufferPointer() as *const u8,
                vs_blob.GetBufferSize(),
            );
            device
                .CreateVertexShader(bytes, None, Some(&mut out))
                .map_err(|e| format!("CreateVertexShader image gagal: {e}"))?;
            out.ok_or_else(|| "VS None".to_string())?
        };

        let ps = unsafe {
            let mut out = None;
            let bytes = std::slice::from_raw_parts(
                ps_blob.GetBufferPointer() as *const u8,
                ps_blob.GetBufferSize(),
            );
            device
                .CreatePixelShader(bytes, None, Some(&mut out))
                .map_err(|e| format!("CreatePixelShader image gagal: {e}"))?;
            out.ok_or_else(|| "PS None".to_string())?
        };

        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<QuadCB>() as u32,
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
                .map_err(|e| format!("CreateBuffer image cbuffer gagal: {e}"))?;
            out.ok_or_else(|| "CBuffer None".to_string())?
        };

        crate::log_info!(
            "Gambar dimuat penuh pada resolusi asli {}x{}: {}",
            width,
            height,
            path.display()
        );

        Ok(Self {
            width,
            height,
            _texture: texture,
            srv_unorm,
            srv_srgb,
            vs,
            ps,
            cbuffer,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &self,
        context: &ID3D11DeviceContext,
        rtv: &ID3D11RenderTargetView,
        linear_sampler: &ID3D11SamplerState,
        point_sampler: &ID3D11SamplerState,
        aniso_sampler: &ID3D11SamplerState,
        target_w: u32,
        target_h: u32,
        scale_mode: ScaleMode,
        scaling_filter: ScalingFilter,
    ) {
        let aperture = DisplayAperture::full(self.width, self.height);
        let placement = compute_quad_placement(aperture, target_w, target_h, scale_mode);

        // Deteksi apakah downscale ekstrem (< 0.5x di salah satu sumbu yang aktif)
        let sampled_w = (placement.display_uv_rect[2] - placement.display_uv_rect[0]) * self.width as f32;
        let sampled_h = (placement.display_uv_rect[3] - placement.display_uv_rect[1]) * self.height as f32;
        let ratio_x = placement.dest_pixels[2].max(1) as f32 / sampled_w.max(1.0);
        let ratio_y = placement.dest_pixels[3].max(1) as f32 / sampled_h.max(1.0);
        let extreme_downscale = ratio_x < 0.5 || ratio_y < 0.5;

        let filter_mode = if placement.is_exact_1to1 {
            0
        } else if scaling_filter == ScalingFilter::Bicubic {
            if extreme_downscale { 3 } else { 1 }
        } else if extreme_downscale {
            3
        } else {
            2
        };

        let half_u = 0.5 / self.width as f32;
        let half_v = 0.5 / self.height as f32;

        let cb = QuadCB {
            ndc_rect: placement.ndc_rect,
            uv_clamp: [half_u, half_v, 1.0 - half_u, 1.0 - half_v],
            corner_uv: [
                [placement.corner_uvs[0][0], placement.corner_uvs[0][1], 0.0, 0.0],
                [placement.corner_uvs[1][0], placement.corner_uvs[1][1], 0.0, 0.0],
                [placement.corner_uvs[2][0], placement.corner_uvs[2][1], 0.0, 0.0],
                [placement.corner_uvs[3][0], placement.corner_uvs[3][1], 0.0, 0.0],
            ],
            tex_size: [self.width as f32, self.height as f32],
            filter_mode,
            _pad: 0.0,
        };

        let active_srv = if filter_mode == 0 {
            &self.srv_unorm
        } else {
            &self.srv_srgb
        };

        unsafe {
            context.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            context.UpdateSubresource(
                &self.cbuffer,
                0,
                None,
                &cb as *const QuadCB as *const _,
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
            context.PSSetShaderResources(0, Some(&[Some(active_srv.clone())]));
            context.PSSetSamplers(
                0,
                Some(&[
                    Some(linear_sampler.clone()),
                    Some(point_sampler.clone()),
                    Some(aniso_sampler.clone()),
                ]),
            );
            context.Draw(4, 0);
            // Lepas SRV agar resource state tetap bersih
            context.PSSetShaderResources(0, Some(&[None]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_ps_uses_explicit_catmull_rom_rgba() {
        let src = build_image_ps_hlsl();
        assert!(src.contains("sample_catmull_rom_rgba("));
        assert!(!src.contains("sample_catmull_rom("));
    }
}
