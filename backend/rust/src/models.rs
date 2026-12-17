//! ← Models.kt：ConversionSettings / RgbAdjustment 的 Rust 对应。
//!
//! 对照关系：
//! - `ConversionSettings.hdrIntensity * fineTuneBrightness` → `Settings::total_exposure()`
//!   （Electron 前端已移除「微调明暗」，改用峰值亮度统一控制：总曝光 = 峰值/白点 = 2^EV，
//!   与 Main.kt:454 `peak = (peakNits / whiteNits).coerceAtLeast(1.0)` 一致）
//! - `peakNits` / `whiteNits` 默认值：Kotlin 后端回退 1000/203，**Electron UI 与 CLI 统一为 500/203**
//!   （2026-10 起；此前 CLI/UI 为 574 = 203×2^1.5EV）。

use std::fmt;

/// 输出格式；对应 Electron 前端 outputFormat（png / jpg / jpg_icc / ultra_hdr）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    /// 普通 HDR PNG（BT.2020 ICC，见 assets/2020_profile.icc 注入路径）
    Png,
    /// 普通 JPEG（Rec.2020/PQ 像素直出，无增益图）。CLI 的 "jpg" 已映射到 `UltraHdr`
    /// （Kotlin `/convert` 语义），本变体仅作 API 使用。
    Jpg,
    /// HDR JPEG：ICC 增益（Display-P3 + ICC），对应前端 "jpg_icc"
    JpgIcc,
    /// Ultra HDR JPEG：增益图 + MPF + GContainer/hdrgm XMP + ICC（Kotlin "jpg" 语义）
    UltraHdr,
}

impl OutputFormat {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "png" | "hdr-png" => Ok(Self::Png),
            "jpg" | "jpeg" => Ok(Self::UltraHdr), // Kotlin /convert 的 "jpg" 即 Ultra HDR
            "jpg-icc" | "jpeg-icc" | "jpg_icc" => Ok(Self::JpgIcc),
            "ultra-hdr" | "ultrahdr" | "uhdr" => Ok(Self::UltraHdr),
            other => Err(format!(
                "未知输出格式: {other}（可选 png | jpg | jpg-icc | ultra-hdr）"
            )),
        }
    }

    /// 默认输出文件扩展名。
    pub fn ext(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpg | Self::JpgIcc | Self::UltraHdr => "jpg",
        }
    }
}

impl fmt::Display for OutputFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Png => "png",
            Self::Jpg => "jpg",
            Self::JpgIcc => "jpg-icc",
            Self::UltraHdr => "ultra-hdr",
        };
        f.write_str(s)
    }
}

/// ← Models.kt `RgbAdjustment`（默认 red=0.96, green=1.0, blue=1.0）。
#[derive(Debug, Clone, Copy)]
pub struct RgbAdjustment {
    pub red: f64,
    pub green: f64,
    pub blue: f64,
}

impl Default for RgbAdjustment {
    fn default() -> Self {
        Self {
            red: 0.96,
            green: 1.0,
            blue: 1.0,
        }
    }
}

/// ← Models.kt `ConversionSettings` 的 Rust 对应（保留 Kotlin 字段语义）。
#[derive(Debug, Clone)]
pub struct Settings {
    /// 峰值亮度（尼特）：画面最亮点亮度（目标上限），与白点解耦。
    /// 默认 500 = 203×2^1.3EV（Electron UI / CLI 统一）。
    pub peak_nits: f64,
    /// 白点（SDR 参考白，尼特，BT.2408）。默认 203。
    pub white_nits: f64,
    /// 伽马。默认 0.9（仅 legacy 变换 / 视频逐帧路径；图片 ICC 与 Ultra HDR 走明度 B 曲线）。
    pub gamma: f64,
    /// 白点滚降系数 0..1（1=白点到峰值，0=白点不提亮）：视频链路与旧图片调用方使用。
    pub rolloff: f64,
    /// 图片页「全局亮度」（尼特）：SDR 白 `y=1` 的目标输出亮度（范围参考白~峰值）。
    /// 只替换旧 `rolloff` 参数的来源（反解 `r_eff`），**不改核心 B 曲线与锚点**：
    /// 全局增益仍由 `m = tone_exposure(峰值/白点, y_max)` 决定，Ultra HDR 局部镜面高光算法也不变。
    /// Some 时代替旧 `rolloff`；None = 旧行为（直接使用 `rolloff`）。视频链路不使用本字段。
    pub global_brightness_nits: Option<f64>,
    /// 图片亮度曲线伽马 0.1..2（默认 1.0）：`y^γ` 后再走 B 曲线，**只改亮度、不改色度**。
    /// 只作用于图片链路（ICC 路径 + Ultra HDR 增益图，两者共用同一曲线）。
    /// 与下面的 `gamma`（视频/legacy 的逐通道伽马）分开：那个会改饱和度，且 Ultra HDR
    /// 的增益图（单通道标量）表达不了。
    pub image_gamma: f64,
    /// 增益图分辨率分母（1=全分辨率，2=1/2，4=1/4）；影响产物大小。
    pub gain_scale: u32,
    /// 图片 ICC 路径输出色域：None/'2020'（默认）/ 'p3' / 'srgb'。
    pub output_gamut: Option<String>,
    /// RGB 通道调整（仅 legacy 变换 / 视频逐帧路径；图片 ICC 已改为输出色域）。
    pub rgb: RgbAdjustment,
    /// JPEG 质量 0..1（默认 1.0=100%），仅 jpg 类输出生效。
    pub quality: f64,
    /// 主图用原始 sRGB 像素 + sRGB ICC（实验，对应 Kotlin primarySrgb）。
    pub primary_srgb: bool,
    /// 增益图高光扩展 EV（← Kotlin ConversionSettings.hdrIntensity）。
    /// None = 峰值联动 log2(峰值/白点)（CLI 默认）；Some 时直接使用（服务器对齐 Kotlin 默认 1.18）。
    pub hdr_intensity: Option<f64>,
    /// ICC 配置文件路径（None = 自动探测 assets/2020_profile.icc）。
    /// 注意：**不属于** Kotlin ConversionSettings —— 对应后端起服务时加载的 ICC
    /// （Kotlin `resolveIccProfilePath`，png / jpg_icc 均注入 2020_profile.icc）。
    pub icc_path: Option<String>,
    /// 输入传递函数（内容区参数，P1）：None/'srgb' = 默认 sRGB；支持
    /// 'rec709'/'g22'/'g28'/'rec2020_10'/'rec2020_12'/'lin'/'pq'/'hlg'（hdr_preview 同表）。
    pub input_transfer: Option<String>,
    /// 输入色域（内容区参数，P1）：None/'709' = 默认 BT.709；支持 hdr_preview 11 色域表。
    pub input_primaries: Option<String>,
    /// 输出色域拓展强度 0..1（仅 ICC 路径 png / jpg_icc）：
    /// 0 = 只做 colorimetric 转换（旧行为，观感不变）；1 = 把 sRGB 色域边界映射到目标
    /// 色域边界（真正用满 P3 / BT.2020 的体积）。见 `convert::apply_hdr_rec2020_pq`。
    /// Ultra HDR 路径不受此参数影响（增益图按规范只改亮度，见 `ultra_hdr.rs`）。
    pub gamut_expand: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            peak_nits: 500.0,
            white_nits: 203.0,
            gamma: 0.9,
            rolloff: 0.45,
            global_brightness_nits: None,
            image_gamma: 1.0,
            gain_scale: 1,
            output_gamut: None,
            rgb: RgbAdjustment::default(),
            quality: 1.0,
            primary_srgb: false,
            hdr_intensity: None,
            icc_path: None,
            input_transfer: None,
            input_primaries: None,
            gamut_expand: 1.0,
        }
    }
}

impl Settings {
    /// 总曝光 = 峰值/白点（2^EV）。对应 Kotlin `ConversionSettings.totalExposure`
    /// 与 Main.kt:454 的 `peak` 计算（coerceAtLeast(1.0) 防 <1）。
    pub fn total_exposure(&self) -> f64 {
        (self.peak_nits / self.white_nits).max(1.0)
    }

    /// 增益图 maxBoost = 2^EV = 峰值/白点（README：图片 Ultra HDR 增益图 maxBoost 随峰值联动）。
    pub fn max_boost(&self) -> f64 {
        self.total_exposure()
    }

    /// EV = log2(峰值/白点)，用于视频 MaxCLL/NPL/PAM 峰值换算。
    pub fn ev(&self) -> f64 {
        (self.peak_nits / self.white_nits).log2()
    }

    /// 图片侧「全局亮度」目标 G（尼特），已钳制到 `[参考白, 峰值]`；None = 直接使用 `rolloff`。
    pub fn global_brightness(&self) -> Option<f64> {
        self.global_brightness_nits
            .filter(|v| v.is_finite())
            .map(|g| {
                let white = self.white_nits.max(1e-6);
                let peak = self.peak_nits.max(white);
                g.clamp(white, peak)
            })
    }

    /// 增益图实际 EV：显式 hdr_intensity 优先，否则峰值联动（2^EV = 峰值/白点）。
    pub fn gain_ev(&self) -> f64 {
        self.hdr_intensity.unwrap_or_else(|| self.ev())
    }
}
