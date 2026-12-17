//! hdrconv —— Rust 版 HDR 转换 CLI（库根）。
//!
//! 模块划分与已存档的 Kotlin 后端（archive/kotlin-backend/）一一对应（Kotlin 已停止维护，
//! 本模块为唯一引擎）。模块头部 `←` 注释标注对应 Kotlin 源文件，仅供对照：
//!
//! | Rust 模块        | 对应 Kotlin 源文件（已存档）            | 状态           |
//! |------------------|----------------------------------------|----------------|
//! | `cli`            | Electron 前端 settings（无对应文件）   | 已接线（clap） |
//! | `models`         | Models.kt（ConversionSettings 等）     | 已接线         |
//! | `convert`        | HdrConverter.kt（变换核心 + 图像IO）   | Rec.2020/PQ 已移植（png/jpg_icc 管线）；legacy 待接线 |
//! | `ultra_hdr`      | UltraHdrEncoder.kt（编码器+重建）      | 已移植（增益图/双 JPEG/XMP/MPF/ICC + 视频帧重建；主图改"原汤化原食"） |
//! | `icc`            | IccInjector.kt（ICC 注入）             | 已移植（PNG iCCP / JPEG APP2） |
//! | `colorspace`     | ColorSpaceDetector.kt（探测）          | 已移植 + 扩展（Rec.2020/DCI-P3/ProPhoto、PNG iCCP 解压、返回嵌入 ICC） |
//! | `gpu`            | HdrGpuJni.kt + backend/cuda/hdr_gpu.h  | FFI 就绪（feature `gpu`）；DLL 仅导出 JNI，启用需 CUDA 侧补 C-ABI 导出 |
//! | `video`          | video_converter.js + mp4_hdr.js        | 已移植（逐帧重建/编码管道/mdcv+clli 注入） |

pub mod cli;
pub mod colorspace;
pub mod convert;
pub mod eclipsa;
pub mod gpu;
pub mod hdr_meta;
pub mod icc;
pub mod models;
pub mod server;
pub mod st2094_50;
pub mod ultra_hdr;
pub mod video;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use rayon::prelude::*;

use models::{OutputFormat, Settings};

/// 单文件转换结果。
#[derive(Debug)]
pub struct ConvertOutcome {
    pub width: u32,
    pub height: u32,
    pub detected_space: colorspace::InputColorSpace,
}

/// 单文件转换管线。
///
/// 步骤对应 Kotlin `Main.kt` 的 /convert 处理（`encodeAndInjectIcc`，Main.kt:585）：
/// 1. 读图（← `HdrConverter.readImageAsRgba`，HdrConverter.kt:235）
/// 2. 色彩空间探测（← `ColorSpaceDetector.detect`；Rust 扩展：返回空间 + 嵌入 ICC 字节）
/// 3. 变换：png / jpg_icc 走 Rec.2020/PQ 管线
///    （← `HdrConverter.applyHdrTransformToRec2020Pq`，HdrConverter.kt:149；
///    jpg=UltraHDR 对应 `UltraHdrEncoder.encode`，UltraHdrEncoder.kt:954）
/// 4. 编码输出 + ICC 注入：png / jpg-icc 走 Rec.2020/PQ + ICC（对齐 Kotlin
///    `encodeAndInjectIcc`）；jpg / ultra-hdr 走增益图链路（`UltraHdrEncoder.encode`，
///    主图 = 原始输入像素，**原汤化原食**：不转色域，主图 ICC 按检测空间/嵌入 ICC 选定）
///
/// 当前实现：四种格式全部可用 — png / jpg-icc 像素与 Kotlin 逐位对齐；
/// ultra-hdr 结构对齐（JPEG 编码器不同 → 字节流不一致，但增益图数学/XMP 数值一致）。
pub fn convert_image(
    input: &Path,
    output: &Path,
    settings: &Settings,
    format: OutputFormat,
) -> Result<ConvertOutcome> {
    // 1) 读图
    let img = convert::read_image_rgba(input)?;

    // 2) 探测输入色彩空间（ICC > EXIF > JFIF/PNG > UNKNOWN；含嵌入 ICC 字节）
    let detected = colorspace::detect(input);

    // 3+4) 变换 + 编码 + ICC（与 Kotlin encodeAndInjectIcc 行为一致）
    let bytes = encode_image_bytes(&img, settings, format, Some(&detected))?;
    std::fs::write(output, bytes).with_context(|| format!("写入输出失败: {}", output.display()))?;

    Ok(ConvertOutcome {
        width: img.width,
        height: img.height,
        detected_space: detected.space,
    })
}

/// 编码为输出字节（供 /convert 写盘与 /preview dataUrl 复用）。
///
/// png / jpg-icc：Rec.2020/PQ 变换 + ICC 注入（与 Kotlin `encodeAndInjectIcc` 一致）；
/// jpg / ultra-hdr：增益图链路（主图 = 原始输入像素，原汤化原食）。
/// @param detected 输入色彩空间探测结果（预览场景可传 None → 按未声明/Unknown 处理）。
pub fn encode_image_bytes(
    img: &convert::ImageData,
    settings: &Settings,
    format: OutputFormat,
    detected: Option<&colorspace::DetectedColorSpace>,
) -> Result<Vec<u8>> {
    // Ultra HDR 走增益图链路：主图保持原始像素/原始色彩空间（「原汤化原食」）。
    // **不经过** Rec.2020/PQ 变换，也**不做**输出色域拓展（gamut extension）——
    // 增益图是单通道 log2 增益、对 R/G/B 乘同一系数，规范规定 HDR 图色彩空间 = SDR 主图
    // 色彩空间（主图 ICC 即声明）；在此做色度拉伸会违反格式语义，详见 ultra_hdr.rs。
    if format == OutputFormat::UltraHdr {
        return ultra_hdr::encode_ultra_hdr(&img.pixels, img.width, img.height, settings, detected);
    }
    let transformed = match gpu::try_gpu_rec2020_pq(img, settings) {
        Some(px) => convert::ImageData {
            pixels: px,
            width: img.width,
            height: img.height,
        },
        None => convert::apply_hdr_rec2020_pq(img, settings)?,
    };
    match format {
        OutputFormat::Png => {
            let bytes = convert::encode_png_bytes(&transformed)?;
            icc::inject_icc_into_png(&bytes, &resolve_icc(settings)?)
        }
        OutputFormat::Jpg => convert::encode_jpeg_bytes(&transformed, settings.quality),
        OutputFormat::JpgIcc => {
            let bytes = convert::encode_jpeg_bytes(&transformed, settings.quality)?;
            icc::inject_icc_into_jpeg(&bytes, &resolve_icc(settings)?)
        }
        OutputFormat::UltraHdr => unreachable!("Ultra HDR 已在上方提前返回"),
    }
}

/// gain application space 名 → ST 2094-50 `chromaticities_mode`
/// （0=sRGB/BT.709、1=P3、2=BT.2020）。BT.709 与 sRGB 基色完全相同，故归到 mode 0。
/// 未识别/编码器回退的情况沿用 BT.2020（紧凑 C.3.8 默认语义）。
fn gain_space_from_primaries(name: &str) -> u8 {
    match name {
        "p3" => st2094_50::GAIN_SPACE_P3,
        "709" | "srgb" => st2094_50::GAIN_SPACE_SRGB,
        _ => st2094_50::GAIN_SPACE_REC2020,
    }
}

/// gain application space 名 → 上报给前端的短名（analyze 结果用）
fn gain_space_name(name: &str) -> &'static str {
    match name {
        "p3" => "p3",
        "709" | "srgb" => "srgb",
        _ => "2020",
    }
}

/// CLI 入口（由 `src/main.rs` 调用）。
pub fn run(cli: cli::Cli) -> Result<()> {
    // 子命令：HTTP 服务（Electron 引擎切换入口；与 Kotlin JAR 相同的端口行协议）
    if let Some(cli::Command::Serve(s)) = &cli.cmd {
        let host = s.host.clone();
        let port = s.port;
        let rt = tokio::runtime::Runtime::new().context("创建 tokio runtime 失败")?;
        return rt.block_on(server::serve(&host, port));
    }
    // 子命令：视频转换
    if let Some(cli::Command::Video(v)) = &cli.cmd {
        let input = PathBuf::from(&v.input);
        let output = v.output.as_deref().map(PathBuf::from).unwrap_or_else(|| {
            let mut s = video::pos_last_dot(&input);
            s.push_str("_hdr.mp4");
            PathBuf::from(s)
        });
        let opts = video::VideoOptions {
            peak_nits: v.peak,
            white_nits: v.white_point,
            gamma: v.gamma,
            rolloff: v.rolloff,
            image_gamma: v.image_gamma,
            crf: v.crf,
            encoder: v.encoder.clone(),
            max_width: v.max_width,
            jobs: v.jobs,
            ffmpeg: v.ffmpeg.clone(),
            ffprobe: v.ffprobe.clone(),
            eclipsa: v.eclipsa,
            eclipsa_scheme: v.eclipsa_scheme.clone(),
            eclipsa_windows: v.eclipsa_windows,
        };
        let out = video::run_video(&input, &output, &opts)?;
        println!(
            "✓ {} -> {}（{} 帧, {}x{}, 编码器 {}）",
            input.display(),
            output.display(),
            out.frames,
            out.width,
            out.height,
            out.encoder_used
        );
        return Ok(());
    }

    // 子命令：Eclipsa 后处理（对已完成 HDR10 MP4 附加 ST 2094-50 动态元数据）
    // 路径 1：文件级后处理与引擎解耦，Electron 主进程在视频转换收尾时 spawn 本子命令。
    if let Some(cli::Command::AttachEclipsa(a)) = &cli.cmd {
        let input = PathBuf::from(&a.input);
        let output = a.output.as_deref().map(PathBuf::from).unwrap_or_else(|| {
            let mut s = video::pos_last_dot(&input);
            s.push_str("_eclipsa.mp4");
            PathBuf::from(s)
        });
        let ffmpeg = video::find_tool(a.ffmpeg.as_deref(), "ffmpeg")?;
        let ffprobe = video::find_tool(a.ffprobe.as_deref(), "ffprobe")?;
        let opts = eclipsa::EclipsaOptions {
            ref_white_nits: a.ref_white,
            max_cll: a.max_cll,
            max_fall: a.max_fall,
            scheme: if a.scheme == "uniform" {
                eclipsa::WindowScheme::Uniform
            } else {
                eclipsa::WindowScheme::Scene
            },
            uniform_windows: a.windows.max(1),
            scene_threshold: a.scene_threshold,
            min_window_sec: a.min_window_sec,
            gain_space: gain_space_from_primaries(&a.primaries),
            base_is_hlg: a.transfer == "hlg",
            source_transfer: None, // attach 侧沿用 base_is_hlg 语义
            sdr_peak_nits: 1000.0, // attach 无 SDR 分支，占位
            rolloff: 0.45,         // attach 分析的是已滚降的 HDR10 基带，不参与换算
            image_gamma: 1.0,      // attach 同上（基带已成形）
            ffmpeg,
            ffprobe,
        };
        let out = eclipsa::attach_eclipsa(&input, &output, &opts)?;
        println!(
            "✓ {} -> {}（{} 窗 / {} 条 ST 2094-50 SEI）",
            input.display(),
            output.display(),
            out.windows.len(),
            out.total_sei
        );
        return Ok(());
    }

    // 子命令：Eclipsa 纯分析（只输出窗口表 JSON，供预览端动态 2094-50 预生成；不注入）
    if let Some(cli::Command::AnalyzeEclipsa(a)) = &cli.cmd {
        let input = PathBuf::from(&a.input);
        let ffmpeg = video::find_tool(a.ffmpeg.as_deref(), "ffmpeg")?;
        let ffprobe = video::find_tool(a.ffprobe.as_deref(), "ffprobe")?;
        // 解析出的源传函（auto → 探测结果），回填 JSON 供前端语义化显示
        let src_tf = match a.transfer.as_str() {
            "pq" => eclipsa::SourceTransfer::Pq,
            "hlg" => eclipsa::SourceTransfer::Hlg,
            "sdr" => eclipsa::SourceTransfer::Sdr,
            _ => eclipsa::probe_source_transfer(&ffprobe, &input)?,
        };
        let opts = eclipsa::EclipsaOptions {
            ref_white_nits: a.ref_white,
            max_cll: 0,
            max_fall: 0,
            scheme: if a.scheme == "uniform" {
                eclipsa::WindowScheme::Uniform
            } else {
                eclipsa::WindowScheme::Scene
            },
            uniform_windows: a.windows.max(1),
            scene_threshold: a.scene_threshold,
            min_window_sec: a.min_window_sec,
            gain_space: gain_space_from_primaries(&a.primaries),
            base_is_hlg: false,
            source_transfer: Some(src_tf),
            sdr_peak_nits: a.peak_nits,
            rolloff: a.rolloff.clamp(0.0, 1.0),
            image_gamma: a.image_gamma.clamp(0.1, 2.0),
            ffmpeg,
            ffprobe,
        };
        let ana = eclipsa::analyze_eclipsa(&input, &opts)?;
        let win_json: Vec<serde_json::Value> = ana
            .windows
            .iter()
            .map(|w| {
                let t = |f: usize| ((f as f64 / ana.fps) * 1000.0).round() / 1000.0;
                serde_json::json!({
                    "start_frame": w.start_frame,
                    "end_frame": w.end_frame,
                    "start_time": t(w.start_frame),
                    "end_time": t(w.end_frame + 1),
                    "max_cll_nits": w.max_cll_nits,
                    "h_baseline": w.h_baseline,
                    "raw": w.raw,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "frame_count": ana.frame_count,
                "fps": ana.fps,
                "gain_space": gain_space_name(&a.primaries),
                "transfer": match src_tf {
                    eclipsa::SourceTransfer::Pq => "pq",
                    eclipsa::SourceTransfer::Hlg => "hlg",
                    eclipsa::SourceTransfer::Sdr => "sdr",
                },
                "windows": win_json,
            }))?
        );
        return Ok(());
    }

    // 子命令：读取 HDR 元数据（mdcv/clli/2094-50）→ JSON
    if let Some(cli::Command::ReadHdrMeta(r)) = &cli.cmd {
        let ffmpeg = video::find_tool(r.ffmpeg.as_deref(), "ffmpeg")?;
        let ffprobe = video::find_tool(r.ffprobe.as_deref(), "ffprobe")?;
        let json = hdr_meta::read_hdr_meta_file(&PathBuf::from(&r.input), &ffmpeg, &ffprobe)?;
        println!("{}", serde_json::to_string_pretty(&json)?);
        return Ok(());
    }

    // 图片转换入口校验
    if cli.inputs.is_empty() {
        return Err(anyhow!(
            "缺少输入图片路径（图片：hdrconv <图片...>；视频：hdrconv video <视频> -o out.mp4）"
        ));
    }

    let format = OutputFormat::parse(&cli.format).map_err(|e| anyhow!(e))?;

    // --check：只探测输入色彩空间
    if cli.check {
        for input in &cli.inputs {
            let detected = colorspace::detect(Path::new(input));
            println!("{input}: 色彩空间 = {}", detected.space);
        }
        return Ok(());
    }

    let settings = cli::settings_from_cli(&cli);

    // 默认并发 = 核心数/2 + 1（与 Electron 批量转换一致）
    let jobs = cli.jobs.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| (n.get() / 2 + 1).max(1))
            .unwrap_or(2)
    });

    let tasks: Vec<(PathBuf, PathBuf)> = cli
        .inputs
        .iter()
        .map(|i| {
            let input = PathBuf::from(i);
            let output = derive_output(&input, cli.output.as_deref(), format);
            (input, output)
        })
        .collect();

    let convert_one = |(input, output): &(PathBuf, PathBuf)| -> Result<()> {
        match convert_image(input, output, &settings, format) {
            Ok(o) => {
                println!(
                    "✓ {} -> {} ({}x{}, 探测={})",
                    input.display(),
                    output.display(),
                    o.width,
                    o.height,
                    o.detected_space
                );
                Ok(())
            }
            Err(e) => {
                eprintln!("✗ {}: {e:#}", input.display());
                Err(e)
            }
        }
    };

    let fails;
    if tasks.len() > 1 && jobs > 1 {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(jobs).build()?;
        let results: Vec<Result<()>> = pool.install(|| tasks.par_iter().map(convert_one).collect());
        fails = results.iter().filter(|r| r.is_err()).count();
    } else {
        fails = tasks.iter().filter(|t| convert_one(t).is_err()).count();
    }

    if fails > 0 {
        eprintln!(
            "完成：{}/{} 成功，{fails} 失败",
            tasks.len() - fails,
            tasks.len()
        );
    }
    Ok(())
}

/// 输出路径推导：显式指定（仅单输入）或 `<输入名>.hdr.<格式扩展名>`。
fn derive_output(input: &Path, explicit: Option<&str>, format: OutputFormat) -> PathBuf {
    if let Some(out) = explicit {
        return PathBuf::from(out);
    }
    let mut name = input.file_stem().unwrap_or_default().to_os_string();
    name.push(".hdr.");
    name.push(format.ext());
    input.with_file_name(name)
}

/// 解析 ICC 配置文件：显式 --icc 优先；否则按输出色域选：
/// 2020 → assets/2020_profile.icc（现成的 Rec.2020 + PQ）；P3 / sRGB → 程序化生成的 PQ profile。
///
/// 注意：像素一律是 PQ 编码，因此**不能**复用 `display_p3_primary.icc` / `build_srgb_icc()`
/// （它们是 sRGB TRC，标在 PQ 像素上会严重错色）。P3/sRGB 的 PQ profile 由
/// `ultra_hdr::build_pq_icc_for_gamut` 生成（主色 + PQ `curv` + `cicp`）。
pub(crate) fn resolve_icc(settings: &Settings) -> Result<Vec<u8>> {
    if let Some(p) = settings.icc_path.as_deref() {
        return icc::read_icc_profile(Path::new(p));
    }
    match settings.output_gamut.as_deref().unwrap_or("2020") {
        "p3" | "display-p3" | "displayp3" => {
            ultra_hdr::build_pq_icc_for_gamut("p3").ok_or_else(|| anyhow!("生成 P3 + PQ ICC 失败"))
        }
        "srgb" | "709" => ultra_hdr::build_pq_icc_for_gamut("srgb")
            .ok_or_else(|| anyhow!("生成 sRGB + PQ ICC 失败")),
        _ => {
            let p = icc::find_default_icc()
                .ok_or_else(|| anyhow!("找不到 ICC 配置文件（assets/2020_profile.icc）"))?;
            icc::read_icc_profile(&p)
        }
    }
}
