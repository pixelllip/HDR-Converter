use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::models::{OutputFormat, RgbAdjustment, Settings};

/// HDR 转换 CLI：HDR PNG / HDR JPEG（ICC 增益）/ Ultra HDR JPEG / 视频 HDR10
///
/// 参数集对齐 Electron 前端 settings（峰值亮度 / 白点 / 伽马 / RGB 通道），
/// 默认值见 `models.rs` 与 Models.kt 对照。
#[derive(Parser, Debug, Clone)]
#[command(name = "hdrconv", version, about, long_about = None)]
pub struct Cli {
    /// 输入图片路径（多个 = 批量转换；使用 `video` 子命令时可不填）
    #[arg()]
    pub inputs: Vec<String>,

    /// 输出路径（仅单输入生效；默认不指定时生成 `<输入名>.hdr.<ext>`）
    #[arg(short, long)]
    pub output: Option<String>,

    /// 输出格式：png | jpg | jpg-icc | ultra-hdr
    /// 注意：**jpg 即 Ultra HDR**（Kotlin `/convert` 的 "jpg" 语义 = 增益图链路）；
    /// jpg-icc = ICC 增益 JPEG（Rec.2020/PQ）
    #[arg(short = 'f', long, default_value = "png")]
    pub format: String,

    /// 峰值亮度（尼特），范围 400~1250，默认 500（= 203×2^1.3EV，与 Electron UI 一致）
    #[arg(long, default_value_t = 500.0)]
    pub peak: f64,

    /// 白点（SDR 参考白，尼特，BT.2408），默认 203
    #[arg(long, default_value_t = 203.0)]
    pub white_point: f64,

    /// 伽马，默认 0.9（仅 legacy 变换 / 视频链路使用；图片 ICC 与 Ultra HDR 走明度曲线）
    #[arg(long, default_value_t = 0.9)]
    pub gamma: f64,

    /// 白点滚降系数 0..1（1=白点到峰值，0=白点不提亮）；ICC（png/jpg-icc）与 Ultra HDR 共用
    #[arg(long, default_value_t = 0.45)]
    pub rolloff: f64,

    /// 图片全局亮度（尼特，SDR 白 y=1 的目标输出亮度，参考白~峰值）；只换算成旧 rolloff，不改核心曲线/锚点
    #[arg(long)]
    pub global_brightness: Option<f64>,

    /// 图片亮度曲线伽马 0.1..2（默认 1.0）：y^γ 后再走 B 曲线，只改亮度、不改色度；
    /// ICC（png/jpg-icc）与 Ultra HDR 增益图共用
    #[arg(long, default_value_t = 1.0)]
    pub image_gamma: f64,

    /// 图片 ICC 路径输出色域：2020（默认）| p3 | srgb（png/jpg-icc；Ultra HDR 主图跟随输入）
    #[arg(long, default_value = "2020")]
    pub output_gamut: String,

    /// 输出色域拓展强度 0..1（仅 png / jpg-icc）：0 = 只换容器（观感不变），
    /// 1 = 把 sRGB 色域边界映射到目标色域边界（真正用满 P3 / BT.2020）
    #[arg(long, default_value_t = 1.0)]
    pub gamut_expand: f64,

    /// RGB 通道调整 `r,g,b`（仅 legacy 变换生效；图片 ICC/Ultra HDR 已改为明度曲线，不再使用）
    #[arg(long, value_parser = parse_rgb)]
    pub rgb: Option<(f64, f64, f64)>,

    /// JPEG 质量 0..1（默认 1.0 = 100%，仅 jpg 类输出生效）
    #[arg(long, default_value_t = 1.0)]
    pub quality: f64,

    /// 主图用原始 sRGB 像素 + sRGB ICC（实验开关，对应 Kotlin primarySrgb）
    #[arg(long)]
    pub primary_srgb: bool,

    /// ICC 配置文件路径（默认自动探测 assets/2020_profile.icc；png / jpg-icc 注入用）
    #[arg(long)]
    pub icc: Option<String>,

    /// 批量最大并发数（默认 = 核心数/2 + 1）
    #[arg(short = 'j', long)]
    pub jobs: Option<usize>,

    /// 只探测输入色彩空间并打印，不转换
    #[arg(long)]
    pub check: bool,

    /// 子命令（视频转换）
    #[command(subcommand)]
    pub cmd: Option<Command>,
}

/// 子命令。
#[derive(Subcommand, Debug, Clone)]
pub enum Command {
    /// 视频 → HDR10 MP4（逐帧重建；← video_converter.js convertVideoFrames）
    Video(VideoArgs),
    /// 对已完成的 HDR10（HEVC）MP4 附加 ST 2094-50 动态元数据（Eclipsa 后处理）
    AttachEclipsa(AttachEclipsaArgs),
    /// 只分析不分窗注入：输出逐窗 ST 2094-50 窗口表 JSON（供预览端动态 2094-50 渲染预生成）
    AnalyzeEclipsa(AnalyzeEclipsaArgs),
    /// 读取视频内嵌 HDR 元数据（mdcv/clli/2094-50）并输出 JSON（供编辑器/预览使用）
    ReadHdrMeta(ReadHdrMetaArgs),
    /// 启动常驻 HTTP 服务（1:1 复刻 Kotlin 后端端点，供 Electron 主进程切换）
    Serve(ServeArgs),
}

/// `hdrconv read-hdr-meta` 参数：读取视频 HDR 元数据（容器盒 + 2094-50 动态元数据）。
#[derive(Args, Debug, Clone)]
pub struct ReadHdrMetaArgs {
    /// 输入视频（MP4/WebM/MKV/IVF/Annex B 均可，由 ffprobe 探测 codec）
    #[arg(required = true)]
    pub input: String,

    /// ffmpeg.exe 路径（默认自动探测 backend/ffmpeg/）
    #[arg(long)]
    pub ffmpeg: Option<PathBuf>,

    /// ffprobe.exe 路径（默认自动探测 backend/ffmpeg/）
    #[arg(long)]
    pub ffprobe: Option<PathBuf>,
}

/// `hdrconv attach-eclipsa` 参数：文件级后处理，作用于编码完成的 HDR10 MP4。
#[derive(Args, Debug, Clone)]
pub struct AttachEclipsaArgs {
    /// 输入 HDR10 MP4（HEVC；x265/nvenc 输出）
    #[arg(required = true)]
    pub input: String,

    /// 输出 MP4（默认 `<输入名>_eclipsa.mp4`）
    #[arg(short, long)]
    pub output: Option<String>,

    /// SDR 参考白（尼特，BT.2408），默认 203
    #[arg(long, default_value_t = 203.0)]
    pub ref_white: f64,

    /// max-cll（尼特，补回 mdcv/clli 容器盒用），默认 500
    #[arg(long, default_value_t = 500)]
    pub max_cll: u16,

    /// max-fall（尼特，补回 mdcv/clli 容器盒用），默认 400
    #[arg(long, default_value_t = 400)]
    pub max_fall: u16,

    /// 窗口方案：scene（镜头切，默认）| uniform
    #[arg(long, default_value = "scene")]
    pub scheme: String,

    /// uniform 窗口数（默认 3）
    #[arg(long, default_value_t = 3)]
    pub windows: usize,

    /// 场景切检测阈值（默认 0.4）
    #[arg(long, default_value_t = 0.4)]
    pub scene_threshold: f64,

    /// 最小窗口时长（秒，默认 0.5）
    #[arg(long, default_value_t = 0.5)]
    pub min_window_sec: f64,

    /// 输出色域（gain application space）：2020（默认，紧凑 C.3.8 配方）| p3（chromaticities_mode=1）
    /// | srgb/709（chromaticities_mode=0，BT.709 与 sRGB 基色相同）
    #[arg(long, default_value = "2020")]
    pub primaries: String,

    /// 基带传递函数：pq（默认）| hlg（HLG 基带时逐帧 YMAX 按 HLG EOTF+OOTF 换算显示尼特）
    #[arg(long, default_value = "pq")]
    pub transfer: String,

    /// ffmpeg.exe 路径（默认自动探测 backend/ffmpeg/）
    #[arg(long)]
    pub ffmpeg: Option<PathBuf>,

    /// ffprobe.exe 路径（默认自动探测 backend/ffmpeg/）
    #[arg(long)]
    pub ffprobe: Option<PathBuf>,
}

/// `hdrconv analyze-eclipsa` 参数：只运行逐窗分析（signalstats + 分窗 + MaxCLL/Hbaseline），
/// 输出 JSON 窗口表，不注入、不写文件。供「动态 2094-50 预览」在导出前预生成元数据。
#[derive(Args, Debug, Clone)]
pub struct AnalyzeEclipsaArgs {
    /// 输入视频（与导出同样的源素材；预览时以输入为统计对象）
    #[arg(required = true)]
    pub input: String,

    /// SDR 参考白（尼特，BT.2408），默认 203
    #[arg(long, default_value_t = 203.0)]
    pub ref_white: f64,

    /// 窗口方案：scene（镜头切，默认）| uniform
    #[arg(long, default_value = "scene")]
    pub scheme: String,

    /// uniform 窗口数（默认 3）
    #[arg(long, default_value_t = 3)]
    pub windows: usize,

    /// 场景切检测阈值（默认 0.4）
    #[arg(long, default_value_t = 0.4)]
    pub scene_threshold: f64,

    /// 最小窗口时长（秒，默认 0.5）
    #[arg(long, default_value_t = 0.5)]
    pub min_window_sec: f64,

    /// 增益应用空间色域（仅影响 JSON 里声明的色域标签，不参与亮度统计）：2020（默认）| p3
    #[arg(long, default_value = "2020")]
    pub primaries: String,

    /// 源传函（YMAX→尼特换算）：auto（默认，按源 color_transfer 探测，SDR 位深归一）| pq | hlg | sdr
    #[arg(long, default_value = "auto")]
    pub transfer: String,

    /// SDR 源模拟 HDR 峰值（尼特）：SDR 白点映射到的 HDR 峰值（= 导出 峰值亮度 参数；
    /// 仅 transfer=sdr 生效），默认 500
    #[arg(long, default_value_t = 500.0)]
    pub peak_nits: f64,

    /// SDR 源模拟的白点滚降系数 0..1（与导出视频帧重建共用；默认 0.45；
    /// 仅 transfer=sdr 生效）
    #[arg(long, default_value_t = 0.45)]
    pub rolloff: f64,

    /// SDR 源模拟的亮度域伽马（0.1~2，默认 1.0；与导出视频帧重建的 imageGamma 共用；仅 transfer=sdr 生效）
    #[arg(long, default_value_t = 1.0)]
    pub image_gamma: f64,

    /// ffmpeg.exe 路径（默认自动探测 backend/ffmpeg/）
    #[arg(long)]
    pub ffmpeg: Option<PathBuf>,

    /// ffprobe.exe 路径（默认自动探测 backend/ffmpeg/）
    #[arg(long)]
    pub ffprobe: Option<PathBuf>,
}

/// `hdrconv serve` 参数。
#[derive(Args, Debug, Clone)]
pub struct ServeArgs {
    /// 监听地址（默认 127.0.0.1）
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    /// 监听端口（默认 0 = 自动选可用端口，打印 HDR_BACKEND_PORT:<port>）
    #[arg(short, long)]
    pub port: Option<u16>,
}

/// `hdrconv video` 参数（← video_converter.js settings/opts）。
#[derive(Args, Debug, Clone)]
pub struct VideoArgs {
    /// 输入视频（SDR）
    #[arg(required = true)]
    pub input: String,

    /// 输出 MP4（默认 `<输入名>_hdr.mp4`）
    #[arg(short, long)]
    pub output: Option<String>,

    /// 峰值亮度（尼特），默认 500（max-cll / npl / PAM 归一峰值）
    #[arg(long, default_value_t = 500.0)]
    pub peak: f64,

    /// 白点（SDR 参考白，尼特，BT.2408），默认 203
    #[arg(long, default_value_t = 203.0)]
    pub white_point: f64,

    /// 伽马（高光掩膜曲线），默认 0.9
    #[arg(long, default_value_t = 0.9)]
    pub gamma: f64,

    /// 白点滚降系数 0..1（1=白点到峰值，0=白点保持参考白）；默认 0.45。
    /// 与图片侧共用同一亮度 B 曲线（中调抬升 + 白点滚降）
    #[arg(long, default_value_t = 0.45)]
    pub rolloff: f64,

    /// 亮度域伽马（中调明暗，0.1~2，默认 1.0）：与图片侧 image_gamma 同式，只改亮度不改色度
    #[arg(long, default_value_t = 1.0)]
    pub image_gamma: f64,

    /// 编码质量 CRF，默认 20
    #[arg(long, default_value_t = 20)]
    pub crf: u32,

    /// 编码器：x265 | nvenc | av1 | av1-nvenc（默认 x265；不可用时自动降级回退）
    #[arg(long, default_value = "x265")]
    pub encoder: String,

    /// 处理宽度上限（>0 时缩放省内存），默认 0 = 原始分辨率
    #[arg(long)]
    pub max_width: Option<u32>,

    /// 帧处理并发（默认 = 核心数，上限 8）
    #[arg(short = 'j', long)]
    pub jobs: Option<usize>,

    /// ffmpeg.exe 路径（默认自动探测 backend/ffmpeg/）
    #[arg(long)]
    pub ffmpeg: Option<PathBuf>,

    /// ffprobe.exe 路径（默认自动探测 backend/ffmpeg/）
    #[arg(long)]
    pub ffprobe: Option<PathBuf>,

    /// 附加 ST 2094-50 动态元数据（Eclipsa；仅 HEVC 输出 x265/nvenc 支持）
    #[arg(long)]
    pub eclipsa: bool,

    /// Eclipsa 窗口方案：scene（镜头切，默认）| uniform
    #[arg(long, default_value = "scene")]
    pub eclipsa_scheme: String,

    /// Eclipsa uniform 窗口数（默认 3）
    #[arg(long, default_value_t = 3)]
    pub eclipsa_windows: usize,
}

fn parse_rgb(s: &str) -> Result<(f64, f64, f64), String> {
    let parts: Vec<&str> = s.split(',').map(str::trim).collect();
    if parts.len() != 3 {
        return Err("RGB 需为 r,g,b 三个值，如 0.96,1.0,1.0".into());
    }
    let v = |i: usize| {
        parts[i]
            .parse::<f64>()
            .map_err(|_| format!("无法解析通道值 '{}'", parts[i]))
    };
    Ok((v(0)?, v(1)?, v(2)?))
}

/// 由 CLI 参数构造 Settings。
pub fn settings_from_cli(cli: &Cli) -> Settings {
    Settings {
        peak_nits: cli.peak,
        white_nits: cli.white_point,
        gamma: cli.gamma,
        rolloff: cli.rolloff.clamp(0.0, 1.0),
        global_brightness_nits: cli.global_brightness.filter(|v| v.is_finite()),
        gain_scale: 1,
        output_gamut: Some(cli.output_gamut.clone()),
        image_gamma: cli.image_gamma.clamp(0.1, 2.0),
        rgb: cli
            .rgb
            .map(|(r, g, b)| RgbAdjustment {
                red: r,
                green: g,
                blue: b,
            })
            .unwrap_or_default(),
        quality: cli.quality,
        primary_srgb: cli.primary_srgb,
        hdr_intensity: None, // CLI：增益图 EV 默认峰值联动（服务器由 hdr_intensity 字段驱动）
        icc_path: cli.icc.clone(),
        input_transfer: None, // CLI 无输入解读参数（默认 sRGB/709，由服务器/前端设置）
        input_primaries: None,
        gamut_expand: cli.gamut_expand.clamp(0.0, 1.0),
    }
}

/// 供测试等场景直接解析格式字符串。
pub fn parse_format(s: &str) -> Result<OutputFormat, String> {
    OutputFormat::parse(s)
}
