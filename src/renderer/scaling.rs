use crate::config::ScaleMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayAperture {
    pub coded_width: u32,
    pub coded_height: u32,
    pub offset_x: u32,
    pub offset_y: u32,
    pub crop_width: u32,
    pub crop_height: u32,
    pub par_num: u32,
    pub par_den: u32,
    pub rotation_deg: u32,
}

impl DisplayAperture {
    pub fn full(width: u32, height: u32) -> Self {
        Self {
            coded_width: width.max(1),
            coded_height: height.max(1),
            offset_x: 0,
            offset_y: 0,
            crop_width: width.max(1),
            crop_height: height.max(1),
            par_num: 1,
            par_den: 1,
            rotation_deg: 0,
        }
    }

    pub fn normalized_rotation(self) -> u32 {
        match self.rotation_deg % 360 {
            90 => 90,
            180 => 180,
            270 => 270,
            _ => 0,
        }
    }

    /// Dimensi tampilan efektif setelah aperture crop, pixel aspect ratio, dan rotasi.
    pub fn effective_display_size(self) -> (u32, u32) {
        let mut w = self.crop_width.max(1) as f64;
        let h = self.crop_height.max(1) as f64;
        if self.par_num > 0 && self.par_den > 0 && self.par_num != self.par_den {
            w *= (self.par_num as f64) / (self.par_den as f64);
        }
        let (ew, eh) = match self.normalized_rotation() {
            90 | 270 => (h, w),
            _ => (w, h),
        };
        (ew.round().max(1.0) as u32, eh.round().max(1.0) as u32)
    }

    /// Batas UV aperture di ruang texture coded [0..1]x[0..1].
    pub fn aperture_uv_bounds(self) -> [f32; 4] {
        let cw = self.coded_width.max(1) as f32;
        let ch = self.coded_height.max(1) as f32;
        let u0 = (self.offset_x as f32) / cw;
        let v0 = (self.offset_y as f32) / ch;
        let u1 = ((self.offset_x + self.crop_width).min(self.coded_width) as f32) / cw;
        let v1 = ((self.offset_y + self.crop_height).min(self.coded_height) as f32) / ch;
        [u0, v0, u1, v1]
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuadPlacement {
    /// NDC bounds: [left, top, right, bottom] where (-1, 1) is top-left, (1, -1) is bottom-right.
    pub ndc_rect: [f32; 4],
    /// Display-oriented normalized sub-rect inside [0..1]x[0..1] after Fill/Center crop.
    pub display_uv_rect: [f32; 4],
    /// 4 corner UVs in coded texture space corresponding to quad corners: TL, TR, BL, BR.
    pub corner_uvs: [[f32; 2]; 4],
    /// True if 1 display pixel == 1 source texel (memungkinkan exact 1:1 sampling tanpa blur).
    pub is_exact_1to1: bool,
    /// Actual destination pixel rect [x, y, w, h] on target monitor.
    pub dest_pixels: [i32; 4],
}

pub fn map_display_uv_to_coded_uv(du: f32, dv: f32, aperture: DisplayAperture) -> [f32; 2] {
    let (sx, sy) = match aperture.normalized_rotation() {
        90 => (dv, 1.0 - du),
        180 => (1.0 - du, 1.0 - dv),
        270 => (1.0 - dv, du),
        _ => (du, dv),
    };
    let [u0, v0, u1, v1] = aperture.aperture_uv_bounds();
    [u0 + sx * (u1 - u0), v0 + sy * (v1 - v0)]
}

pub fn compute_quad_placement(
    aperture: DisplayAperture,
    target_w: u32,
    target_h: u32,
    mode: ScaleMode,
) -> QuadPlacement {
    let tw = target_w.max(1) as f64;
    let th = target_h.max(1) as f64;
    let (ew_u, eh_u) = aperture.effective_display_size();
    let ew = ew_u as f64;
    let eh = eh_u as f64;

    let (dest_x, dest_y, dest_w, dest_h, du0, dv0, du1, dv1, is_1to1) = match mode {
        ScaleMode::Stretch => {
            let exact = ew_u == target_w.max(1)
                && eh_u == target_h.max(1)
                && aperture.par_num == aperture.par_den;
            (0.0, 0.0, tw, th, 0.0_f64, 0.0_f64, 1.0_f64, 1.0_f64, exact)
        }
        ScaleMode::Fill => {
            let target_aspect = tw / th;
            let content_aspect = ew / eh;
            let (u0, v0, u1, v1) = if (content_aspect - target_aspect).abs() < 1e-6 {
                (0.0, 0.0, 1.0, 1.0)
            } else if content_aspect > target_aspect {
                let keep = target_aspect / content_aspect;
                let margin = (1.0 - keep) * 0.5;
                (margin, 0.0, 1.0 - margin, 1.0)
            } else {
                let keep = content_aspect / target_aspect;
                let margin = (1.0 - keep) * 0.5;
                (0.0, margin, 1.0, 1.0 - margin)
            };
            let exact = ew_u == target_w.max(1)
                && eh_u == target_h.max(1)
                && aperture.par_num == aperture.par_den;
            (0.0, 0.0, tw, th, u0, v0, u1, v1, exact)
        }
        ScaleMode::Fit => {
            let scale = (tw / ew).min(th / eh);
            let draw_w = (ew * scale).round().clamp(1.0, tw);
            let draw_h = (eh * scale).round().clamp(1.0, th);
            let dx = ((tw - draw_w) * 0.5).floor();
            let dy = ((th - draw_h) * 0.5).floor();
            let exact = (draw_w as u32 == ew_u)
                && (draw_h as u32 == eh_u)
                && aperture.par_num == aperture.par_den;
            (dx, dy, draw_w, draw_h, 0.0, 0.0, 1.0, 1.0, exact)
        }
        ScaleMode::Center => {
            let (dx, draw_w, u0, u1) = if ew <= tw {
                (((tw - ew) * 0.5).floor(), ew, 0.0, 1.0)
            } else {
                let keep = tw / ew;
                let margin = (1.0 - keep) * 0.5;
                (0.0, tw, margin, 1.0 - margin)
            };
            let (dy, draw_h, v0, v1) = if eh <= th {
                (((th - eh) * 0.5).floor(), eh, 0.0, 1.0)
            } else {
                let keep = th / eh;
                let margin = (1.0 - keep) * 0.5;
                (0.0, th, margin, 1.0 - margin)
            };
            let exact = aperture.par_num == aperture.par_den;
            (dx, dy, draw_w, draw_h, u0, v0, u1, v1, exact)
        }
    };

    let ndc_left = ((dest_x / tw) * 2.0 - 1.0) as f32;
    let ndc_right = (((dest_x + dest_w) / tw) * 2.0 - 1.0) as f32;
    let ndc_top = (1.0 - (dest_y / th) * 2.0) as f32;
    let ndc_bottom = (1.0 - ((dest_y + dest_h) / th) * 2.0) as f32;

    let d_u0 = du0 as f32;
    let d_v0 = dv0 as f32;
    let d_u1 = du1 as f32;
    let d_v1 = dv1 as f32;

    let tl = map_display_uv_to_coded_uv(d_u0, d_v0, aperture);
    let tr = map_display_uv_to_coded_uv(d_u1, d_v0, aperture);
    let bl = map_display_uv_to_coded_uv(d_u0, d_v1, aperture);
    let br = map_display_uv_to_coded_uv(d_u1, d_v1, aperture);

    QuadPlacement {
        ndc_rect: [ndc_left, ndc_top, ndc_right, ndc_bottom],
        display_uv_rect: [d_u0, d_v0, d_u1, d_v1],
        corner_uvs: [tl, tr, bl, br],
        is_exact_1to1: is_1to1,
        dest_pixels: [
            dest_x as i32,
            dest_y as i32,
            dest_w as i32,
            dest_h as i32,
        ],
    }
}

pub fn parse_rational_fps(num: u32, den: u32) -> Option<f64> {
    if num == 0 || den == 0 {
        return None;
    }
    let fps = (num as f64) / (den as f64);
    if fps.is_finite() && fps > 0.0 && fps <= 1000.0 {
        Some(fps)
    } else {
        None
    }
}

pub fn parse_aspect_ratio(num: u32, den: u32) -> (u32, u32) {
    if num == 0 || den == 0 {
        (1, 1)
    } else {
        (num, den)
    }
}

pub fn format_duration_100ns(hns: i64) -> String {
    if hns <= 0 {
        return "00:00".to_string();
    }
    let total_ms = (hns / 10_000) as u64;
    let total_sec = total_ms / 1000;
    let ms = total_ms % 1000;
    let hours = total_sec / 3600;
    let mins = (total_sec % 3600) / 60;
    let secs = total_sec % 60;
    if hours > 0 {
        format!("{hours:02}:{mins:02}:{secs:02}.{ms:03}")
    } else {
        format!("{mins:02}:{secs:02}.{ms:03}")
    }
}

/// Fungsi HLSL Catmull-Rom Bicubic (4x4 taps, dengan clamp ke aperture agar macroblock padding tidak bocor).
pub const HLSL_BICUBIC_HELPERS: &str = r#"
float4 cubic_weights(float x)
{
    float x2 = x * x;
    float x3 = x2 * x;
    float w0 = -0.5 * x3 + x2 - 0.5 * x;
    float w1 =  1.5 * x3 - 2.5 * x2 + 1.0;
    float w2 = -1.5 * x3 + 2.0 * x2 + 0.5 * x;
    float w3 =  0.5 * x3 - 0.5 * x2;
    return float4(w0, w1, w2, w3);
}

float sample_catmull_rom_r(Texture2D<float> tex, SamplerState samp, float2 uv, float2 texSize, float4 uvClamp)
{
    float2 samplePos = uv * texSize - 0.5;
    float2 f = frac(samplePos);
    float2 baseTexel = floor(samplePos);

    float4 wx = cubic_weights(f.x);
    float4 wy = cubic_weights(f.y);

    float2 invSize = 1.0 / texSize;
    float accum = 0.0;

    [unroll]
    for (int j = -1; j <= 2; ++j)
    {
        float yWeight = (j == -1) ? wy.x : ((j == 0) ? wy.y : ((j == 1) ? wy.z : wy.w));
        float accum_row = 0.0;

        [unroll]
        for (int i = -1; i <= 2; ++i)
        {
            float xWeight = (i == -1) ? wx.x : ((i == 0) ? wx.y : ((i == 1) ? wx.z : wx.w));
            float2 coord = (baseTexel + float2(i, j) + 0.5) * invSize;
            coord = clamp(coord, uvClamp.xy, uvClamp.zw);
            accum_row += tex.SampleLevel(samp, coord, 0).r * xWeight;
        }
        accum += accum_row * yWeight;
    }
    return accum;
}

float2 sample_catmull_rom_rg(Texture2D<float2> tex, SamplerState samp, float2 uv, float2 texSize, float4 uvClamp)
{
    float2 samplePos = uv * texSize - 0.5;
    float2 f = frac(samplePos);
    float2 baseTexel = floor(samplePos);

    float4 wx = cubic_weights(f.x);
    float4 wy = cubic_weights(f.y);

    float2 invSize = 1.0 / texSize;
    float2 accum = float2(0.0, 0.0);

    [unroll]
    for (int j = -1; j <= 2; ++j)
    {
        float yWeight = (j == -1) ? wy.x : ((j == 0) ? wy.y : ((j == 1) ? wy.z : wy.w));
        float2 accum_row = float2(0.0, 0.0);

        [unroll]
        for (int i = -1; i <= 2; ++i)
        {
            float xWeight = (i == -1) ? wx.x : ((i == 0) ? wx.y : ((i == 1) ? wx.z : wx.w));
            float2 coord = (baseTexel + float2(i, j) + 0.5) * invSize;
            coord = clamp(coord, uvClamp.xy, uvClamp.zw);
            accum_row += tex.SampleLevel(samp, coord, 0).rg * xWeight;
        }
        accum += accum_row * yWeight;
    }
    return accum;
}

float4 sample_catmull_rom_rgba(Texture2D<float4> tex, SamplerState samp, float2 uv, float2 texSize, float4 uvClamp)
{
    float2 samplePos = uv * texSize - 0.5;
    float2 f = frac(samplePos);
    float2 baseTexel = floor(samplePos);

    float4 wx = cubic_weights(f.x);
    float4 wy = cubic_weights(f.y);

    float2 invSize = 1.0 / texSize;
    float4 accum = float4(0.0, 0.0, 0.0, 0.0);

    [unroll]
    for (int j = -1; j <= 2; ++j)
    {
        float yWeight = (j == -1) ? wy.x : ((j == 0) ? wy.y : ((j == 1) ? wy.z : wy.w));
        float4 accum_row = float4(0.0, 0.0, 0.0, 0.0);

        [unroll]
        for (int i = -1; i <= 2; ++i)
        {
            float xWeight = (i == -1) ? wx.x : ((i == 0) ? wx.y : ((i == 1) ? wx.z : wx.w));
            float2 coord = (baseTexel + float2(i, j) + 0.5) * invSize;
            coord = clamp(coord, uvClamp.xy, uvClamp.zw);
            accum_row += tex.SampleLevel(samp, coord, 0) * xWeight;
        }
        accum += accum_row * yWeight;
    }
    return accum;
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aperture_crops_1920x1088_to_1920x1080() {
        let ap = DisplayAperture {
            coded_width: 1920,
            coded_height: 1088,
            offset_x: 0,
            offset_y: 0,
            crop_width: 1920,
            crop_height: 1080,
            par_num: 1,
            par_den: 1,
            rotation_deg: 0,
        };
        assert_eq!(ap.effective_display_size(), (1920, 1080));
        let bounds = ap.aperture_uv_bounds();
        assert!((bounds[0] - 0.0).abs() < 1e-6);
        assert!((bounds[1] - 0.0).abs() < 1e-6);
        assert!((bounds[2] - 1.0).abs() < 1e-6);
        assert!((bounds[3] - (1080.0 / 1088.0)).abs() < 1e-6);

        let quad = compute_quad_placement(ap, 1920, 1080, ScaleMode::Fill);
        assert!(quad.is_exact_1to1);
        assert_eq!(quad.dest_pixels, [0, 0, 1920, 1080]);
        // Bottom corners must land exactly at 1080/1088, never 1.0
        assert!((quad.corner_uvs[2][1] - (1080.0 / 1088.0)).abs() < 1e-6);
    }

    #[test]
    fn fill_fit_center_stretch_uv_and_rects() {
        // 3840x2160 (16:9) on 2560x1080 (21:9 ultrawide)
        let ap = DisplayAperture::full(3840, 2160);

        // Fill: full width, crops top & bottom proportionally
        let fill = compute_quad_placement(ap, 2560, 1080, ScaleMode::Fill);
        assert_eq!(fill.dest_pixels, [0, 0, 2560, 1080]);
        assert!(!fill.is_exact_1to1);
        assert!(fill.display_uv_rect[1] > 0.1);
        assert!(fill.display_uv_rect[3] < 0.9);

        // Fit: height 1080 -> width 1920, centered horizontally with 320px pillarbox on each side
        let fit = compute_quad_placement(ap, 2560, 1080, ScaleMode::Fit);
        assert_eq!(fit.dest_pixels, [320, 0, 1920, 1080]);
        assert_eq!(fit.display_uv_rect, [0.0, 0.0, 1.0, 1.0]);

        // Center 1:1 native: 3840x2160 centered on 2560x1080 -> crops center 2560x1080, 1:1!
        let center = compute_quad_placement(ap, 2560, 1080, ScaleMode::Center);
        assert!(center.is_exact_1to1);
        assert_eq!(center.dest_pixels, [0, 0, 2560, 1080]);
        assert!((center.display_uv_rect[2] - center.display_uv_rect[0] - (2560.0 / 3840.0)).abs() < 1e-5);
        assert!((center.display_uv_rect[3] - center.display_uv_rect[1] - (1080.0 / 2160.0)).abs() < 1e-5);

        // Center 1:1 native: small 1280x720 on 1920x1080 -> centered box (320, 180, 1280, 720)
        let small = DisplayAperture::full(1280, 720);
        let center_small = compute_quad_placement(small, 1920, 1080, ScaleMode::Center);
        assert!(center_small.is_exact_1to1);
        assert_eq!(center_small.dest_pixels, [320, 180, 1280, 720]);

        // Stretch
        let stretch = compute_quad_placement(ap, 2560, 1080, ScaleMode::Stretch);
        assert_eq!(stretch.dest_pixels, [0, 0, 2560, 1080]);
        assert_eq!(stretch.display_uv_rect, [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn rotation_swaps_dimensions_and_rotates_corners() {
        let mut ap = DisplayAperture::full(1920, 1080);
        ap.rotation_deg = 90;
        assert_eq!(ap.effective_display_size(), (1080, 1920));

        let quad = compute_quad_placement(ap, 1080, 1920, ScaleMode::Stretch);
        assert!(quad.is_exact_1to1);
        // Display TL(0,0) -> coded (0, 1); TR(1,0) -> coded (0, 0)
        assert!((quad.corner_uvs[0][0] - 0.0).abs() < 1e-6);
        assert!((quad.corner_uvs[0][1] - 1.0).abs() < 1e-6);
        assert!((quad.corner_uvs[1][0] - 0.0).abs() < 1e-6);
        assert!((quad.corner_uvs[1][1] - 0.0).abs() < 1e-6);
    }

    #[test]
    fn rational_fps_and_duration_parsing() {
        let ntsc = parse_rational_fps(24000, 1001).unwrap();
        assert!((ntsc - 23.976023976).abs() < 1e-5);
        let sixty = parse_rational_fps(60, 1).unwrap();
        assert!((sixty - 60.0).abs() < 1e-9);
        assert_eq!(parse_rational_fps(60, 0), None);
        assert_eq!(parse_aspect_ratio(0, 1), (1, 1));
        assert_eq!(format_duration_100ns(655_000_000), "01:05.500");
    }

    #[test]
    fn hlsl_helpers_are_explicitly_typed() {
        // Regresi: helper generik `sample_catmull_rom(Texture2D, ...)` memicu
        // error X3017 saat dipanggil dengan `Texture2D<float>` / `Texture2D<float2>`.
        assert!(HLSL_BICUBIC_HELPERS.contains("float sample_catmull_rom_r(Texture2D<float> tex,"));
        assert!(HLSL_BICUBIC_HELPERS.contains("float2 sample_catmull_rom_rg(Texture2D<float2> tex,"));
        assert!(HLSL_BICUBIC_HELPERS.contains("float4 sample_catmull_rom_rgba(Texture2D<float4> tex,"));
        assert!(!HLSL_BICUBIC_HELPERS.contains("float4 sample_catmull_rom("));
    }
}
