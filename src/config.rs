use crate::taskbar::TaskbarMode;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ScaleMode {
    #[default]
    Fill,
    Fit,
    Center,
    Stretch,
}

impl ScaleMode {
    pub fn label_id(self) -> &'static str {
        match self {
            ScaleMode::Fill => "Fill",
            ScaleMode::Fit => "Fit",
            ScaleMode::Center => "Center (1:1 Native)",
            ScaleMode::Stretch => "Stretch",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ScalingFilter {
    #[default]
    Bicubic,
    Bilinear,
}

impl ScalingFilter {
    pub fn label_id(self) -> &'static str {
        match self {
            ScalingFilter::Bicubic => "Tajam (Bicubic / Catmull-Rom)",
            ScalingFilter::Bilinear => "Standar (Bilinear)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FpsMode {
    #[default]
    Native,
    Fps30,
    Fps60,
    Fps120,
}

impl FpsMode {
    pub fn target_fps(self) -> Option<u32> {
        match self {
            FpsMode::Native => None,
            FpsMode::Fps30 => Some(30),
            FpsMode::Fps60 => Some(60),
            FpsMode::Fps120 => Some(120),
        }
    }

    pub fn label_id(self) -> &'static str {
        match self {
            FpsMode::Native => "Native (Sesuai Video)",
            FpsMode::Fps30 => "30",
            FpsMode::Fps60 => "60",
            FpsMode::Fps120 => "120",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WallpaperKind {
    DefaultShader,
    Image,
    Video,
    Shader,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub kind: WallpaperKind,
    pub path: Option<PathBuf>,
    pub scale_mode: ScaleMode,
    pub scaling_filter: ScalingFilter,
    pub fps_mode: FpsMode,
    pub muted: bool,
    pub auto_pause: bool,
    #[serde(default)]
    pub taskbar_mode: TaskbarMode,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            kind: WallpaperKind::DefaultShader,
            path: None,
            scale_mode: ScaleMode::Fill,
            scaling_filter: ScalingFilter::Bicubic,
            fps_mode: FpsMode::Native,
            muted: true,
            auto_pause: true,
            taskbar_mode: TaskbarMode::Default,
        }
    }
}

impl AppConfig {
    pub fn set_from_path(&mut self, path: PathBuf) -> Result<WallpaperKind, String> {
        let kind = classify_wallpaper_path(&path)
            .ok_or_else(|| format!("Ekstensi file tidak didukung: {}", path.display()))?;
        self.kind = kind;
        self.path = Some(path);
        Ok(kind)
    }

    pub fn from_json_str(raw: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(raw)
    }

    pub fn to_json_pretty(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }
}

pub fn classify_wallpaper_path(path: &Path) -> Option<WallpaperKind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "mov" | "m4v" | "wmv" | "mkv" | "webm" | "avi" => Some(WallpaperKind::Video),
        "png" | "jpg" | "jpeg" | "bmp" | "webp" => Some(WallpaperKind::Image),
        "hlsl" => Some(WallpaperKind::Shader),
        _ => None,
    }
}

pub fn config_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA")
        && !appdata.is_empty()
    {
        return PathBuf::from(appdata).join("wallpaper-rust");
    }
    std::env::temp_dir().join("wallpaper-rust")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn wallpapers_folder() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE")
        && !profile.is_empty()
    {
        return PathBuf::from(profile).join("Pictures").join("wallpaper-rust");
    }
    config_dir().join("wallpapers")
}

pub fn ensure_wallpapers_folder() -> std::io::Result<PathBuf> {
    let dir = wallpapers_folder();
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub fn load_config() -> AppConfig {
    let path = config_path();
    match fs::read_to_string(&path) {
        Ok(content) => match AppConfig::from_json_str(&content) {
            Ok(mut cfg) => {
                if cfg.kind != WallpaperKind::DefaultShader {
                    if let Some(p) = &cfg.path {
                        if !p.exists() {
                            crate::log_warn!(
                                "File wallpaper pada config tidak ditemukan ({}), kembali ke shader bawaan",
                                p.display()
                            );
                            cfg.kind = WallpaperKind::DefaultShader;
                            cfg.path = None;
                        }
                    } else {
                        cfg.kind = WallpaperKind::DefaultShader;
                    }
                }
                cfg
            }
            Err(err) => {
                crate::log_warn!("Gagal parse config.json ({}), memakai default: {}", path.display(), err);
                AppConfig::default()
            }
        },
        Err(_) => {
            let cfg = AppConfig::default();
            let _ = save_config(&cfg);
            cfg
        }
    }
}

pub fn save_config(cfg: &AppConfig) -> Result<(), String> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Gagal membuat folder config: {e}"))?;
    }
    let json = cfg
        .to_json_pretty()
        .map_err(|e| format!("Gagal serialisasi config: {e}"))?;
    fs::write(&path, json).map_err(|e| format!("Gagal menulis {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_values_match_spec() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.kind, WallpaperKind::DefaultShader);
        assert_eq!(cfg.path, None);
        assert_eq!(cfg.scale_mode, ScaleMode::Fill);
        assert_eq!(cfg.scaling_filter, ScalingFilter::Bicubic);
        assert_eq!(cfg.fps_mode, FpsMode::Native);
        assert!(cfg.muted);
        assert!(cfg.auto_pause);
        assert_eq!(cfg.taskbar_mode, TaskbarMode::Default);
    }

    #[test]
    fn roundtrip_serialize_and_deserialize_all_enums() {
        let cfg = AppConfig {
            kind: WallpaperKind::Video,
            path: Some(PathBuf::from(r"C:\Videos\4k_sample.mp4")),
            scale_mode: ScaleMode::Center,
            scaling_filter: ScalingFilter::Bilinear,
            fps_mode: FpsMode::Fps60,
            muted: false,
            auto_pause: true,
            taskbar_mode: TaskbarMode::Acrylic,
        };
        let json = cfg.to_json_pretty().expect("serialize");
        let parsed = AppConfig::from_json_str(&json).expect("deserialize");
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn taskbar_mode_parsing_and_serialization() {
        let cases = [
            (TaskbarMode::Default, "\"default\""),
            (TaskbarMode::Clear, "\"clear\""),
            (TaskbarMode::Blur, "\"blur\""),
            (TaskbarMode::Acrylic, "\"acrylic\""),
        ];
        for (mode, expected_json) in cases {
            let serialized = serde_json::to_string(&mode).expect("serialize taskbar mode");
            assert_eq!(serialized, expected_json);
            let parsed: TaskbarMode =
                serde_json::from_str(&serialized).expect("deserialize taskbar mode");
            assert_eq!(parsed, mode);
        }
    }

    #[test]
    fn legacy_config_without_taskbar_mode_defaults_to_default() {
        let raw = r#"{
            "kind": "image",
            "path": "C:\\Pictures\\wallpaper.png",
            "scale_mode": "fit",
            "scaling_filter": "bilinear",
            "fps_mode": "fps30",
            "muted": false,
            "auto_pause": true
        }"#;
        let cfg = AppConfig::from_json_str(raw).expect("parse legacy config");
        assert_eq!(cfg.kind, WallpaperKind::Image);
        assert_eq!(cfg.scale_mode, ScaleMode::Fit);
        assert_eq!(cfg.scaling_filter, ScalingFilter::Bilinear);
        assert_eq!(cfg.fps_mode, FpsMode::Fps30);
        assert!(!cfg.muted);
        assert_eq!(cfg.taskbar_mode, TaskbarMode::Default);
    }

    #[test]
    fn partial_json_uses_defaults() {
        let raw = r#"{"scale_mode":"fit","fps_mode":"fps120"}"#;
        let cfg = AppConfig::from_json_str(raw).expect("parse partial");
        assert_eq!(cfg.kind, WallpaperKind::DefaultShader);
        assert_eq!(cfg.scale_mode, ScaleMode::Fit);
        assert_eq!(cfg.scaling_filter, ScalingFilter::Bicubic);
        assert_eq!(cfg.fps_mode, FpsMode::Fps120);
        assert!(cfg.muted);
        assert_eq!(cfg.taskbar_mode, TaskbarMode::Default);
    }

    #[test]
    fn classify_extensions_correctly() {
        assert_eq!(
            classify_wallpaper_path(Path::new("clip.MP4")),
            Some(WallpaperKind::Video)
        );
        assert_eq!(
            classify_wallpaper_path(Path::new("clip.webm")),
            Some(WallpaperKind::Video)
        );
        assert_eq!(
            classify_wallpaper_path(Path::new("pic.webp")),
            Some(WallpaperKind::Image)
        );
        assert_eq!(
            classify_wallpaper_path(Path::new("fx.HLSL")),
            Some(WallpaperKind::Shader)
        );
        assert_eq!(classify_wallpaper_path(Path::new("doc.txt")), None);
    }
}
