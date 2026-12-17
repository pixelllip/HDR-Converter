//! ← st2094_50_inject.js + hevc_inject.js：给 HDR10（HEVC）MP4 附加 ST 2094-50 动态元数据。
//!
//! 流程（与 JS 一致）：
//!   signalstats 逐帧 YMAX → PQ EOTF → 逐窗 MaxCLL(尼特) → Hbaseline=log2(MaxCLL/参考白)
//!   → 参考白配方载荷 → mp4→AnnexB(补 AUD) → 按 AUD 注入 Prefix_SEI
//!   → remux 回 mp4 → 补回 mdcv/clli 盒（复用 video::inject_hdr_boxes）。

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};

use crate::{hdr_meta, st2094_50, video};

/// 窗口划分方案。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowScheme {
    Scene,
    Uniform,
}

/// 分析侧基带传函（逐帧 YMAX → 显示尼特的换算规则；仅 analyze-eclipsa 使用）。
/// 必须与**源素材**一致：PQ/HLG 按各自 EOTF；SDR（gamma 码值）先按位深归一再按
/// BT.709 EOTF 线性化，以 ref_white 为白点（否则 SDR 码值硬套 PQ/HLG 公式会得到
/// 几尼特的假亮度，raw 被钳 0 退化为直通）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceTransfer {
    Pq,
    Hlg,
    Sdr,
}

/// Eclipsa 附加参数（← attachSt2094_50 opts）。
#[derive(Debug, Clone)]
pub struct EclipsaOptions {
    pub ref_white_nits: f64,
    pub max_cll: u16,
    pub max_fall: u16,
    pub scheme: WindowScheme,
    pub uniform_windows: usize,
    pub scene_threshold: f64,
    pub min_window_sec: f64,
    /// gain application space 输出色域（st2094_50::GAIN_SPACE_*；默认 BT.2020，
    /// P3 时载荷走通用分支声明 chromaticities_mode=1）。
    pub gain_space: u8,
    /// 基带传递函数（PQ 默认；hlg 时逐帧 YMAX 用 HLG EOTF+OOTF 换算显示尼特）。
    /// 仅 attach 侧使用；analyze 侧用 source_transfer。
    pub base_is_hlg: bool,
    /// 分析侧源传函：Some 时逐帧 YMAX 按源传函换算尼特（SDR 走位深归一 + BT.709 EOTF ×
    /// sdr_peak_nits，即「模拟导出 HDR 峰值」：SDR 白点 → sdr_peak_nits，与导出链路
    /// peak=峰值/白点 的换算一致）；None = 沿用 base_is_hlg（attach 语义）。
    pub source_transfer: Option<SourceTransfer>,
    /// SDR 源模拟 HDR 峰值（尼特，= 前端「峰值亮度」；仅 analyze 的 SDR 分支生效）。
    pub sdr_peak_nits: f64,
    /// 视频帧重建的白点滚降系数 0..1（仅 analyze 的 SDR 分支生效）：
    /// 与导出 `tone_target(lin, m=峰值/白点, rolloff)` 同式，否则动态 2094-50 预览
    /// 会把 SDR 源按「白点=峰值」估算，与滚降后的实际基带不一致。
    pub rolloff: f64,
    /// 视频帧重建的亮度域伽马（settings.image_gamma，0.1~2，默认 1.0；仅 analyze 的 SDR 分支生效）。
    /// 与导出 `tone_target(lin, m, rolloff, image_gamma)` 同式，保证窗口峰值估算与基带一致。
    pub image_gamma: f64,
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

impl Default for EclipsaOptions {
    fn default() -> Self {
        Self {
            ref_white_nits: 203.0,
            max_cll: 500,
            max_fall: 400,
            scheme: WindowScheme::Scene,
            uniform_windows: 3,
            scene_threshold: 0.4,
            min_window_sec: 0.5,
            gain_space: st2094_50::GAIN_SPACE_REC2020,
            base_is_hlg: false,
            source_transfer: None,
            sdr_peak_nits: 1000.0,
            rolloff: 0.45,
            image_gamma: 1.0,
            ffmpeg: PathBuf::from("backend/ffmpeg/ffmpeg.exe"),
            ffprobe: PathBuf::from("backend/ffmpeg/ffprobe.exe"),
        }
    }
}

/// 结果（← attachSt2094_50 返回）。
#[derive(Debug)]
pub struct EclipsaOutcome {
    pub windows: Vec<EclipsaWindow>,
    pub total_sei: usize,
}

#[derive(Debug)]
pub struct EclipsaWindow {
    pub start_frame: usize,
    pub end_frame: usize,
    pub max_cll_nits: u32,
    pub h_baseline: f64,
    pub raw: u32,
}

fn sh(bin: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new(bin)
        .args(args)
        .output()
        .with_context(|| format!("运行失败: {} {}", bin.display(), args.join(" ")))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let combined = format!("{stdout}\n{stderr}");
    if !out.status.success() {
        bail!(
            "{} 退出码 {}: {}",
            bin.display(),
            out.status.code().unwrap_or(-1),
            combined
                .chars()
                .rev()
                .take(600)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
        );
    }
    Ok(combined)
}

/// 逐帧 YMAX（10-bit limited PQ 码值 0..1023；← perFrameYMax）。
fn per_frame_y_max(ffmpeg: &Path, mp4: &Path) -> Result<Vec<f64>> {
    let txt = sh(
        ffmpeg,
        &[
            "-hide_banner",
            "-i",
            mp4.to_str().unwrap_or(""),
            "-vf",
            "signalstats,metadata=print:key=lavfi.signalstats.YMAX",
            "-an",
            "-f",
            "null",
            "-",
        ],
    )?;
    let mut frames = Vec::new();
    for cap in txt.split("lavfi.signalstats.YMAX=").skip(1) {
        let v: String = cap.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = v.parse::<f64>() {
            frames.push(n);
        }
    }
    Ok(frames)
}

/// BT.709 反向传递（→ 线性 0..1；SDR 分支用，白点对齐 ref_white）。
fn sdr_eotf(v: f64) -> f64 {
    if v <= 0.081 {
        v / 4.5
    } else {
        ((v + 0.099) / 1.099).powf(1.0 / 0.45)
    }
}

/// ffprobe 探测视频流位深（SDR 码值归一用：8/9/10/12/16 → 码值上限 255/511/1023/4095/65535）。
fn probe_bit_depth(ffprobe: &Path, input: &Path) -> Result<u32> {
    let out = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=pix_fmt",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            input.to_str().unwrap_or(""),
        ])
        .output()
        .context("ffprobe 探测位深失败")?;
    let s = String::from_utf8_lossy(&out.stdout);
    let s = s.trim();
    Ok(if s.contains("16le") {
        16
    } else if s.contains("12le") {
        12
    } else if s.contains("10le") {
        10
    } else if s.contains("9le") {
        9
    } else {
        8
    })
}

/// 探测源素材传函（analyze-eclipsa --transfer auto 用）：
/// smpte2084 → PQ；arib-std-b67 → HLG；其余（bt709/smpte170m/未标注/SDR）→ SDR。
/// 探测失败按 SDR 处理（不会让分析整体失败）。
pub fn probe_source_transfer(ffprobe: &Path, input: &Path) -> Result<SourceTransfer> {
    let out = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=color_transfer",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            input.to_str().unwrap_or(""),
        ])
        .output()
        .context("ffprobe 探测源传函失败")?;
    if !out.status.success() {
        return Ok(SourceTransfer::Sdr);
    }
    let s = String::from_utf8_lossy(&out.stdout);
    Ok(match s.trim() {
        "smpte2084" | "smpte2084_unconstrained" => SourceTransfer::Pq,
        "arib-std-b67" => SourceTransfer::Hlg,
        _ => SourceTransfer::Sdr,
    })
}

/// 镜头切检测：返回切割帧下标（← sceneCuts）。
fn scene_cuts(ffmpeg: &Path, mp4: &Path, fps: f64, threshold: f64) -> Result<Vec<usize>> {
    let txt = sh(
        ffmpeg,
        &[
            "-hide_banner",
            "-i",
            mp4.to_str().unwrap_or(""),
            "-vf",
            &format!("select='gt(scene,{threshold})',showinfo"),
            "-an",
            "-f",
            "null",
            "-",
        ],
    )?;
    let mut times = Vec::new();
    for part in txt.split("pts_time:") {
        let v: String = part
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        if let Ok(t) = v.parse::<f64>() {
            times.push(t);
        }
    }
    Ok(times
        .iter()
        .map(|t| (t * fps).round().max(0.0) as usize)
        .collect())
}

/// 窗口划分（← buildWindows）。
fn build_windows(
    frame_count: usize,
    fps: f64,
    cuts: &[usize],
    scheme: WindowScheme,
    uniform_windows: usize,
    min_window_sec: f64,
) -> Vec<(usize, usize)> {
    let mut bounds: Vec<usize> = Vec::new();
    if scheme == WindowScheme::Scene && !cuts.is_empty() {
        let min_frames = (min_window_sec * fps).round().max(1.0) as usize;
        for &c in cuts {
            if c >= min_frames
                && c <= frame_count.saturating_sub(min_frames)
                && (bounds.is_empty() || c - bounds[bounds.len() - 1] >= min_frames)
            {
                bounds.push(c);
            }
        }
    }
    if bounds.iter().filter(|&&b| b > 0 && b < frame_count).count() < 1 {
        let n = uniform_windows.max(1);
        for w in 1..n {
            bounds.push((frame_count * w) / n);
        }
    }
    let mut wins = Vec::new();
    let mut start = 0usize;
    for b in bounds.iter().chain(std::iter::once(&frame_count)) {
        let end = (*b).min(frame_count);
        if end > start {
            wins.push((start, end));
            start = end;
        }
    }
    if wins.is_empty() {
        wins.push((0, frame_count));
    }
    wins
}

// ============================================================
//  Annex B NAL 分割与按 AUD 注入（← hevc_inject.js）
// ============================================================

fn split_nal_units(buf: &[u8]) -> Vec<(usize, usize)> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 3 < buf.len() {
        if buf[i] == 0 && buf[i + 1] == 0 {
            if buf[i + 2] == 1 {
                starts.push(i);
                i += 3;
                continue;
            }
            if i + 3 < buf.len() && buf[i + 2] == 0 && buf[i + 3] == 1 {
                starts.push(i);
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    let mut nals = Vec::with_capacity(starts.len());
    for k in 0..starts.len() {
        let end = if k + 1 < starts.len() {
            starts[k + 1]
        } else {
            buf.len()
        };
        nals.push((starts[k], end));
    }
    nals
}

fn nal_type(buf: &[u8], start: usize) -> u8 {
    let mut p = start;
    if buf[p] == 0 && buf[p + 1] == 0 {
        p = if buf[p + 2] == 1 { p + 3 } else { p + 4 };
    }
    (buf[p] >> 1) & 0x3F
}

/// 按 AUD（type=35）注入 Prefix_SEI（← injectSeiPerAu，position=after-aud）。
fn inject_sei_per_au(src: &[u8], payload_for_au: impl Fn(usize) -> Vec<u8>) -> Result<Vec<u8>> {
    let nals = split_nal_units(src);
    let aud_idx: Vec<usize> = (0..nals.len())
        .filter(|&i| nal_type(src, nals[i].0) == 35)
        .collect();
    if aud_idx.is_empty() {
        bail!("未找到 AUD（建议 x265 加 -x265-params aud=1 重新生成）");
    }
    let mut out = Vec::with_capacity(src.len() + aud_idx.len() * 24);
    let mut au = 0usize;
    for &(start, end) in nals.iter() {
        let is_aud = nal_type(src, start) == 35;
        out.extend_from_slice(&src[start..end]);
        if is_aud {
            // 4 字节开始码 + Prefix_SEI（← JS：Buffer.concat([0,0,0,1], build(payload))）
            let payload = payload_for_au(au);
            let sei = st2094_50::build_prefix_sei_nal(&payload);
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&sei);
            au += 1;
        }
    }
    Ok(out)
}

// ============================================================
//  总入口（← attachSt2094_50）
// ============================================================

/// ffprobe 探测视频流 codec 名（hevc/av1…）。
fn detect_codec(ffprobe: &Path, input: &Path) -> Result<String> {
    let out = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            input.to_str().unwrap_or(""),
        ])
        .output()
        .context("ffprobe codec 探测失败")?;
    if !out.status.success() {
        bail!("ffprobe 探测 codec 失败: {}", input.display());
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        bail!("未探测到视频流 codec");
    }
    Ok(s)
}

/// 逐帧亮度统计 + 分窗 + 每窗 C.3.8 参考白配方载荷（codec 无关，AV1/HEVC 共用）。
struct AnalyzedWindows {
    frame_count: usize,
    fps: f64,
    /// (start_frame, end_frame, max_cll_nits, h_baseline, raw, t35_payload)
    payloads: Vec<(usize, usize, u32, f64, u32, Vec<u8>)>,
}

fn analyze_windows(input: &Path, opts: &EclipsaOptions) -> Result<AnalyzedWindows> {
    // 1) 逐帧 YMAX + fps
    let ymax = per_frame_y_max(&opts.ffmpeg, input)?;
    let frame_count = ymax.len();
    if frame_count == 0 {
        bail!("signalstats 未读到帧数");
    }
    let mut fps = 30.0f64;
    let fps_out = Command::new(&opts.ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=avg_frame_rate",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            input.to_str().unwrap_or(""),
        ])
        .output()?;
    if fps_out.status.success() {
        let s = String::from_utf8_lossy(&fps_out.stdout);
        let s = s.trim();
        if let Some(slash) = s.find('/') {
            if let (Ok(a), Ok(b)) = (s[..slash].parse::<f64>(), s[slash + 1..].parse::<f64>()) {
                if b > 0.0 {
                    fps = a / b;
                }
            }
        } else if let Ok(v) = s.parse::<f64>() {
            fps = v;
        }
    }
    if !(fps > 0.0) {
        fps = 30.0;
    }

    // 2) 镜头切 → 窗口
    let cuts = if opts.scheme == WindowScheme::Scene {
        scene_cuts(&opts.ffmpeg, input, fps, opts.scene_threshold)?
    } else {
        vec![]
    };
    let windows = build_windows(
        frame_count,
        fps,
        &cuts,
        opts.scheme,
        opts.uniform_windows,
        opts.min_window_sec,
    );

    // 3) 每窗 MaxCLL → Hbaseline → 参考白配方载荷
    // YMAX 码值 → 显示尼特：analyze 侧按源传函（PQ EOTF / HLG EOTF+OOTF / SDR 位深归一 +
    // BT.709 EOTF × 参考白）；attach 侧沿用 base_is_hlg 语义（与旧行为完全一致）。
    //
    // ★ 归一化：Hbaseline = log2(MaxCLL / ref_white)，要求 MaxCLL 是**绝对显示尼特**。
    //   PQ EOTF 与 SDR 分支返回的就是绝对尼特（10000 / sdr_peak 满码），但
    //   hlg_display_nits 返回的是 **1000 尼特参考显示器下的显示亮度**（0.75 码 → ~203）。
    //   若直接用后者算 headroom，同一素材切 PQ/HLG 会得到不同的 Hbaseline（HLG 基线被
    //   系统性压低 ≈ log2(1000/10000) = -3.32，元数据整体偏暗）；预览端也因两套量纲而在
    //   PQ/HLG 间不一致。故 HLG 分支按参考显示器峰值（1000 nit）重新定标到绝对尼特：
    //   显示尼特 × (10000 / 参考显示器峰值) → 满码 1.0 = 10000 nit，与 PQ 分支量纲一致。
    const HLG_REF_DISPLAY_NITS: f64 = 1000.0;
    const HLG_ABS_SCALE: f64 = 10000.0 / HLG_REF_DISPLAY_NITS;
    let to_nits: Box<dyn Fn(f64) -> f64> = match opts.source_transfer {
        Some(SourceTransfer::Sdr) => {
            let depth = probe_bit_depth(&opts.ffprobe, input).unwrap_or(8);
            let max_code = ((1u64 << depth) - 1) as f64;
            let sdr_peak = opts.sdr_peak_nits.max(1.0);
            let ref_white = opts.ref_white_nits.max(1.0);
            let rolloff = opts.rolloff.clamp(0.0, 1.0);
            let image_gamma = opts.image_gamma.clamp(0.1, 2.0);
            let m = (sdr_peak / ref_white).max(1.0);
            // 模拟导出链路：SDR 线性 → 亮度 B 曲线（m=峰值/白点、白点按 rolloff 滚降）
            // → 尼特 = t × 参考白。与 `ultra_hdr::reconstruct_linear_hdr_transform` 同式；
            // 不能再用旧的 `线性 × 峰值`——那等价于「白点永远到峰值」，滚降后就高估了。
            Box::new(move |v| {
                let lin = sdr_eotf((v / max_code).clamp(0.0, 1.0));
                crate::ultra_hdr::tone_target(lin, m, rolloff, image_gamma) * ref_white
            })
        }
        Some(SourceTransfer::Hlg) => {
            Box::new(|v| st2094_50::hlg_display_nits((v / 1023.0).clamp(0.0, 1.0)) * HLG_ABS_SCALE)
        }
        Some(SourceTransfer::Pq) => Box::new(|v| st2094_50::pq_eotf((v / 1023.0).clamp(0.0, 1.0))),
        None if opts.base_is_hlg => {
            Box::new(|v| st2094_50::hlg_display_nits((v / 1023.0).clamp(0.0, 1.0)) * HLG_ABS_SCALE)
        }
        None => Box::new(|v| st2094_50::pq_eotf((v / 1023.0).clamp(0.0, 1.0))),
    };
    let mut payloads = Vec::with_capacity(windows.len());
    for (start, end) in &windows {
        let mut mx = 0.0f64;
        for i in *start..*end {
            let v = to_nits(ymax[i]);
            if v > mx {
                mx = v;
            }
        }
        let nits = mx.round() as u32;
        let hb = if nits > 0 {
            (nits as f64 / opts.ref_white_nits).log2()
        } else {
            0.0
        };
        let raw = ((hb.min(6.0).max(0.0) * 10000.0).round() as u32).max(0);
        let payload = st2094_50::t35_payload(&st2094_50::reference_white_app_info_with_gain_space(
            raw as u16,
            opts.gain_space,
        ));
        payloads.push((*start, *end, nits, hb, raw, payload));
    }
    Ok(AnalyzedWindows {
        frame_count,
        fps,
        payloads,
    })
}

fn payload_for_frame(analyzed: &AnalyzedWindows, frame: usize) -> Vec<u8> {
    analyzed
        .payloads
        .iter()
        .find(|p| frame >= p.0 && frame < p.1)
        .map(|p| p.5.clone())
        .unwrap_or_else(|| {
            analyzed
                .payloads
                .last()
                .map(|p| p.5.clone())
                .unwrap_or_default()
        })
}

/// AV1 注入：MP4 → IVF → 逐帧插 metadata OBU → remux 回 MP4。
fn attach_eclipsa_av1(
    input: &Path,
    output: &Path,
    opts: &EclipsaOptions,
) -> Result<EclipsaOutcome> {
    let work = std::env::temp_dir().join(format!("hdr_eclipsa_av1_{}", std::process::id()));
    std::fs::create_dir_all(&work).context("创建临时目录失败")?;

    let result = (|| -> Result<EclipsaOutcome> {
        let analyzed = analyze_windows(input, opts)?;

        // 4) mp4 → IVF（AV1 sample 本就是 low-overhead OBU）
        let ivf_in = work.join("in.ivf");
        sh(
            &opts.ffmpeg,
            &[
                "-hide_banner",
                "-y",
                "-i",
                input.to_str().unwrap_or(""),
                "-c",
                "copy",
                "-f",
                "ivf",
                ivf_in.to_str().unwrap_or(""),
            ],
        )
        .context("MP4 → IVF 提取失败")?;
        let ivf_buf = std::fs::read(&ivf_in).context("读取 IVF 失败")?;

        // 5) 逐帧注入 metadata OBU（帧序号 == 帧索引，对齐窗口）
        let injected = hdr_meta::inject_t35_into_ivf(&ivf_buf, |frame| {
            Some(payload_for_frame(&analyzed, frame))
        });
        let ivf_out = work.join("injected.ivf");
        std::fs::write(&ivf_out, &injected)?;

        // 6) IVF → MP4（av01 sample entry）+ 补 mdcv/clli
        sh(
            &opts.ffmpeg,
            &[
                "-hide_banner",
                "-y",
                "-i",
                ivf_out.to_str().unwrap_or(""),
                "-c",
                "copy",
                "-tag:v",
                "av01",
                "-avoid_negative_ts",
                "make_zero",
                "-movflags",
                "+faststart",
                output.to_str().unwrap_or(""),
            ],
        )
        .context("IVF → MP4 remux 失败")?;
        video::inject_hdr_boxes(output, opts.max_cll, opts.max_fall)?;

        let windows: Vec<EclipsaWindow> = analyzed
            .payloads
            .iter()
            .map(|(s, e, nits, hb, raw, _)| EclipsaWindow {
                start_frame: *s,
                end_frame: e.saturating_sub(1),
                max_cll_nits: *nits,
                h_baseline: *hb,
                raw: *raw,
            })
            .collect();
        Ok(EclipsaOutcome {
            total_sei: analyzed.frame_count, // 每帧一条 metadata OBU
            windows,
        })
    })();

    let _ = std::fs::remove_dir_all(&work);
    result.map_err(|e| anyhow!("Eclipsa AV1 附加失败: {e:#}"))
}

/// 给 HDR10 MP4 附加 ST 2094-50 动态元数据，输出到 outputPath。
/// 自动探测 codec：AV1 → OBU 注入；HEVC → SEI 注入。
pub fn attach_eclipsa(
    input: &Path,
    output: &Path,
    opts: &EclipsaOptions,
) -> Result<EclipsaOutcome> {
    let codec = detect_codec(&opts.ffprobe, input)?;
    if codec == "av1" {
        return attach_eclipsa_av1(input, output, opts);
    }
    if codec != "hevc" && codec != "h265" {
        bail!("Eclipsa 仅支持 HEVC/AV1，收到 codec={codec}");
    }
    let work = std::env::temp_dir().join(format!("hdr_eclipsa_{}", std::process::id()));
    std::fs::create_dir_all(&work).context("创建临时目录失败")?;

    let result = (|| -> Result<EclipsaOutcome> {
        let analyzed = analyze_windows(input, opts)?;

        // 4) mp4 → AnnexB（补 AUD + 提取裸流）
        let es_in = work.join("in.h265");
        sh(
            &opts.ffmpeg,
            &[
                "-hide_banner",
                "-y",
                "-i",
                input.to_str().unwrap_or(""),
                "-c",
                "copy",
                "-bsf:v",
                "hevc_mp4toannexb,hevc_metadata=aud=insert",
                "-f",
                "hevc",
                es_in.to_str().unwrap_or(""),
            ],
        )
        .context("AnnexB 转换失败")?;
        let es_buf = std::fs::read(&es_in).context("读取裸流失败")?;

        // 5) 按 AUD 注入（AU 序号 == 帧序号，源自 same frame counting）
        let payload_for_au = |au: usize| -> Vec<u8> { payload_for_frame(&analyzed, au) };
        let injected = inject_sei_per_au(&es_buf, payload_for_au)?;
        let es_out = work.join("injected.h265");
        std::fs::write(&es_out, &injected)?;

        // 6) remux 回 mp4（hvc1 + avoid_negative_ts + faststart）
        sh(
            &opts.ffmpeg,
            &[
                "-hide_banner",
                "-y",
                "-i",
                es_out.to_str().unwrap_or(""),
                "-c",
                "copy",
                "-tag:v",
                "hvc1",
                "-avoid_negative_ts",
                "make_zero",
                "-movflags",
                "+faststart",
                output.to_str().unwrap_or(""),
            ],
        )
        .context("remux 失败")?;

        // 7) 补回容器静态盒（mdcv / clli）
        video::inject_hdr_boxes(output, opts.max_cll, opts.max_fall)?;

        let total_sei = split_nal_units(&es_buf)
            .iter()
            .filter(|&&(s, _)| nal_type(&es_buf, s) == 35)
            .count();
        Ok(EclipsaOutcome {
            windows: analyzed
                .payloads
                .into_iter()
                .map(|(s, e, nits, hb, raw, _)| EclipsaWindow {
                    start_frame: s,
                    end_frame: e - 1,
                    max_cll_nits: nits,
                    h_baseline: hb,
                    raw,
                })
                .collect(),
            total_sei,
        })
    })();

    let _ = std::fs::remove_dir_all(&work);
    result.map_err(|e| anyhow!("Eclipsa 附加失败: {e:#}"))
}

/// 纯分析结果（不注入、不写文件）：逐窗 MaxCLL / Hbaseline / 帧范围 + 时间范围。
#[derive(Debug)]
pub struct EclipsaAnalysis {
    pub frame_count: usize,
    pub fps: f64,
    pub windows: Vec<EclipsaWindow>,
}

/// 只分析不注入：signalstats 逐帧 YMAX → 分窗（scene/uniform，参数与导出一致）→
/// 每窗 MaxCLL/Hbaseline。供「动态 2094-50 预览」在导出前按当前分窗策略预生成窗口表。
pub fn analyze_eclipsa(input: &Path, opts: &EclipsaOptions) -> Result<EclipsaAnalysis> {
    let analyzed = analyze_windows(input, opts)?;
    let windows = analyzed
        .payloads
        .iter()
        .map(|(s, e, nits, hb, raw, _)| EclipsaWindow {
            start_frame: *s,
            end_frame: e.saturating_sub(1),
            max_cll_nits: *nits,
            h_baseline: *hb,
            raw: *raw,
        })
        .collect();
    Ok(EclipsaAnalysis {
        frame_count: analyzed.frame_count,
        fps: analyzed.fps,
        windows,
    })
}
