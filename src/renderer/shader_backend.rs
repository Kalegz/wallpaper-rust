use std::ffi::CString;
use std::fs;
use std::path::Path;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC, D3D11_USAGE_DEFAULT, ID3D11Buffer,
    ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
    ID3D11VertexShader,
};
use windows::core::{PCSTR, s};

pub const DEFAULT_SHADER_SOURCE: &str = include_str!("../../assets/default.hlsl");

const FULLSCREEN_VS_HLSL: &str = r#"
struct VSOut
{
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut VSMain(uint id : SV_VertexID)
{
    VSOut o;
    float2 uv = float2((id & 1u) ? 1.0 : 0.0, (id & 2u) ? 1.0 : 0.0);
    o.uv = uv;
    o.pos = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    return o;
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct ShaderConstants {
    i_resolution: [f32; 2],
    i_time: f32,
    i_time_delta: f32,
    i_mouse: [f32; 4],
    i_frame: u32,
    _pad: [f32; 3],
}

pub struct ShaderBackend {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cbuffer: ID3D11Buffer,
    frame_index: u32,
    elapsed_sec: f32,
    pub label: String,
}

impl ShaderBackend {
    pub fn new_default(device: &ID3D11Device) -> Result<Self, String> {
        Self::from_source(device, DEFAULT_SHADER_SOURCE, "default.hlsl")
    }

    pub fn from_file(device: &ID3D11Device, path: &Path) -> Result<Self, String> {
        let src = fs::read_to_string(path)
            .map_err(|e| format!("Gagal membaca shader {}: {e}", path.display()))?;
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("custom.hlsl");
        Self::from_source(device, &src, name)
    }

    pub fn from_source(device: &ID3D11Device, source: &str, name: &str) -> Result<Self, String> {
        let vs_blob = compile_hlsl(FULLSCREEN_VS_HLSL, "fullscreen_vs.hlsl", s!("VSMain"), s!("vs_5_0"))?;
        let ps_blob = compile_hlsl(source, name, s!("PSMain"), s!("ps_5_0"))?;

        let vs = unsafe {
            let mut out = None;
            let bytes = std::slice::from_raw_parts(
                vs_blob.GetBufferPointer() as *const u8,
                vs_blob.GetBufferSize(),
            );
            device
                .CreateVertexShader(bytes, None, Some(&mut out))
                .map_err(|e| format!("CreateVertexShader gagal: {e}"))?;
            out.ok_or_else(|| "CreateVertexShader mengembalikan None".to_string())?
        };

        let ps = unsafe {
            let mut out = None;
            let bytes = std::slice::from_raw_parts(
                ps_blob.GetBufferPointer() as *const u8,
                ps_blob.GetBufferSize(),
            );
            device
                .CreatePixelShader(bytes, None, Some(&mut out))
                .map_err(|e| format!("CreatePixelShader gagal: {e}"))?;
            out.ok_or_else(|| "CreatePixelShader mengembalikan None".to_string())?
        };

        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<ShaderConstants>() as u32,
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
                .map_err(|e| format!("CreateBuffer cbuffer shader gagal: {e}"))?;
            out.ok_or_else(|| "CreateBuffer mengembalikan None".to_string())?
        };

        Ok(Self {
            vs,
            ps,
            cbuffer,
            frame_index: 0,
            elapsed_sec: 0.0,
            label: name.to_string(),
        })
    }

    pub fn advance(&mut self, dt_sec: f32) {
        self.elapsed_sec += dt_sec.max(0.0);
        self.frame_index = self.frame_index.wrapping_add(1);
    }

    pub fn render(
        &self,
        context: &ID3D11DeviceContext,
        rtv: &ID3D11RenderTargetView,
        width: u32,
        height: u32,
        dt_sec: f32,
    ) {
        let constants = ShaderConstants {
            i_resolution: [width.max(1) as f32, height.max(1) as f32],
            i_time: self.elapsed_sec,
            i_time_delta: dt_sec.max(0.0),
            i_mouse: [0.0, 0.0, 0.0, 0.0],
            i_frame: self.frame_index,
            _pad: [0.0; 3],
        };

        unsafe {
            context.UpdateSubresource(
                &self.cbuffer,
                0,
                None,
                &constants as *const ShaderConstants as *const _,
                0,
                0,
            );
            context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            context.IASetInputLayout(None);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            context.VSSetShader(&self.vs, None);
            context.PSSetShader(&self.ps, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.cbuffer.clone())]));
            context.Draw(4, 0);
        }
    }
}

pub fn compile_hlsl(
    source: &str,
    source_name: &str,
    entry: PCSTR,
    target: PCSTR,
) -> Result<ID3DBlob, String> {
    let cname = CString::new(source_name).unwrap_or_else(|_| CString::new("shader.hlsl").unwrap());
    let mut code: Option<ID3DBlob> = None;
    let mut err: Option<ID3DBlob> = None;

    let res = unsafe {
        D3DCompile(
            source.as_ptr() as *const _,
            source.len(),
            PCSTR(cname.as_ptr() as *const u8),
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut err),
        )
    };

    let err_text = err.as_ref().and_then(|b| unsafe {
        let len = b.GetBufferSize();
        if len == 0 {
            return None;
        }
        let slice = std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, len);
        let text = String::from_utf8_lossy(slice).trim().to_string();
        if text.is_empty() { None } else { Some(text) }
    });

    if let Err(e) = res {
        let msg = err_text.unwrap_or_else(|| e.to_string());
        return Err(format!("Kompilasi HLSL ({source_name}) gagal: {msg}"));
    }

    if let Some(warnings) = err_text {
        crate::log_warn!("Kompilasi HLSL ({source_name}) selesai dengan warning: {warnings}");
    }

    code.ok_or_else(|| format!("D3DCompile ({source_name}) mengembalikan blob kosong"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer::{image_backend, video_backend};

    #[test]
    fn all_runtime_shaders_compile_with_d3dcompiler() {
        compile_hlsl(
            DEFAULT_SHADER_SOURCE,
            "default.hlsl",
            s!("PSMain"),
            s!("ps_5_0"),
        )
        .expect("shader bawaan harus terkompilasi");
        compile_hlsl(
            FULLSCREEN_VS_HLSL,
            "fullscreen_vs.hlsl",
            s!("VSMain"),
            s!("vs_5_0"),
        )
        .expect("fullscreen vertex shader harus terkompilasi");
        image_backend::compile_shaders_for_self_check()
            .expect("shader gambar (VS + PS) harus terkompilasi");
        video_backend::compile_shaders_for_self_check()
            .expect("shader video (VS + PS, Bicubic + Bilinear) harus terkompilasi");
    }
}
