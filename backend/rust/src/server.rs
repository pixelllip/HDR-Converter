//! axum HTTP 服务：1:1 复刻 Kotlin 后端（archive/kotlin-backend Main.kt）的端点契约。
//!
//! 目标：Electron 主进程把 spawn 目标从 `java -jar` 换成 `hdrconv serve` 即可无缝切换
//! （端口行格式 `HDR_BACKEND_PORT:<port>` 与 Kotlin 一致，main.js 直接可解析）。
//!
//! 端点（与 Kotlin 对齐）：
//!   GET  /health          → { status:"ok", message }（waitReady 依赖）
//!   GET  /progress        → { value, active, message }（单张转换进度轮询）
//!   GET  /status          → { method, threads, capacity, active, gpuName, message }
//!   POST /convert         → ConvertResponse { success, outputPath, outputFormat, message, detectedColorSpace }
//!   POST /cancel          → { ok:"true" }
//!   POST /preview         → PreviewResponse { dataUrl, width, height, aspectRatio }
//!   POST /video-frame     → 原始 PAM 字节（无 outputPath）或 { ok,width,height }（带 outputPath）
//!   POST /batch/convert   → BatchConvertResponse { results, successCount, failCount }
//!   GET  /batch/progress  → BatchProgressResponse { total,done,failed,current,message,running,statuses }
//!   POST /batch/cancel    → { ok:"true" }
//!
//! 与 Kotlin 差异（有意）：转换由 Rust 库函数完成（更快）；kubernetes/gpu 相关字段
//! 返回 CPU 语义；进度状态为尽力而为（Rust 转换很快，轮询窗口小）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;

use crate::models::{OutputFormat, RgbAdjustment, Settings};
use crate::{colorspace, convert, ultra_hdr};

// ============================================================
//  状态（对应 Kotlin ConversionProgress / SingleCancel / BatchProgress / BatchCancel）
// ============================================================

#[derive(Default)]
struct SingleProgress {
    value: f64,
    active: bool,
    message: String,
}

#[derive(Default)]
struct BatchState {
    total: usize,
    done: usize,
    failed: usize,
    current: String,
    message: String,
    running: bool,
    statuses: HashMap<String, String>,
}

#[derive(Default)]
struct ServerState {
    single: Mutex<SingleProgress>,
    batch: Mutex<BatchState>,
    single_cancel: AtomicBool,
    batch_cancel: Mutex<Vec<String>>,
}

type Shared = Arc<ServerState>;

// ============================================================
//  视频逐帧 GPU 帧泵服务（/video-frame）
// ============================================================
//
// 此前 GPU 帧泵（FramePump）只接入了 `hdrconv video` CLI，Electron 走的 HTTP
// `/video-frame` 逐个请求同步跑 CPU `reconstruct_linear_hdr_transform`：即使
// `HDRCONV_GPU=1`，视频转换仍把 8 个核跑满。这里让 HTTP 端点共享一个后台帧泵线程：
//   spawn_blocking 线程：读帧 → 提交 (rgba, 尺寸, 参数, 输入解读 codec) 到服务 → 等自己的 PAM
//   服务线程：独占 FramePump，把提交排队、满槽逐出 / 静默后 flush 的成品按帧号回传
// GPU 被禁用（未设 HDRCONV_GPU=1）、未编译 gpu feature、DLL 缺 codec 符号或单帧失败时，
// 请求线程回退 CPU 重建，行为与旧版一致。`/status` 据此如实上报 method=cuda / cpu。

struct GpuFrameJob {
    id: usize,
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    /// [exposure, gamma, rAdj, gAdj, bAdj, peak, rolloff]
    params: [f64; 7],
    transfer: i32,
    matrix: [f64; 9],
    reply: std::sync::mpsc::SyncSender<anyhow::Result<Vec<u8>>>,
}

struct GpuFrameService {
    tx: Mutex<std::sync::mpsc::Sender<GpuFrameJob>>,
    next_id: std::sync::atomic::AtomicUsize,
}

impl GpuFrameService {
    /// 仅当 `HDRCONV_GPU=1` + gpu feature + DLL 可加载且含视频 codec 符号时启动。
    fn start() -> Option<Self> {
        if !crate::gpu::gpu_enabled() || !crate::gpu::gpu_available() {
            return None;
        }
        // FramePump 需要 channel 发送端；本服务不用它回传（直接用 submit/flush 返回值），
        // 给一个保活接收端避免发送端立即断开。
        let (pump_tx, pump_rx) = std::sync::mpsc::sync_channel::<(usize, Vec<u8>)>(1);
        let pump = match crate::gpu::FramePump::try_new(pump_tx) {
            Some(p) => p,
            None => {
                eprintln!("[gpu] /video-frame：GPU 帧泵不可用（DLL 缺 codec 符号或初始化失败），视频帧走 CPU");
                return None;
            }
        };
        let (tx, rx) = std::sync::mpsc::channel::<GpuFrameJob>();
        let spawned = std::thread::Builder::new()
            .name("gpu-frame-pump".into())
            .spawn(move || {
                // 让 pump 的发送端保持连通（当前实现回传走返回值；保留以防未来切到 channel）
                let _pump_rx_guard = pump_rx;
                gpu_frame_worker(pump, rx)
            });
        match spawned {
            Ok(_handle) => {
                eprintln!("[gpu] /video-frame：GPU 帧泵已启用（CUDA 异步管线）");
                Some(Self {
                    tx: Mutex::new(tx),
                    next_id: std::sync::atomic::AtomicUsize::new(1),
                })
            }
            Err(e) => {
                eprintln!("[gpu] 启动 GPU 帧泵线程失败：{e}，视频帧回退 CPU");
                None
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn reconstruct(
        &self,
        rgba: Vec<u8>,
        width: u32,
        height: u32,
        params: [f64; 7],
        transfer: i32,
        matrix: [f64; 9],
    ) -> anyhow::Result<Vec<u8>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let job = GpuFrameJob {
            id,
            rgba,
            width,
            height,
            params,
            transfer,
            matrix,
            reply: reply_tx,
        };
        self.tx
            .lock()
            .unwrap()
            .send(job)
            .map_err(|_| anyhow::anyhow!("GPU 帧泵线程已退出"))?;
        reply_rx
            .recv_timeout(std::time::Duration::from_secs(120))
            .map_err(|e| anyhow::anyhow!("GPU 帧处理超时/中断: {e}"))?
    }
}

/// 全局单例：首次 /video-frame 或 /status 时初始化。
fn gpu_frame_service() -> Option<&'static GpuFrameService> {
    static SERVICE: std::sync::OnceLock<Option<GpuFrameService>> = std::sync::OnceLock::new();
    SERVICE.get_or_init(GpuFrameService::start).as_ref()
}

type GpuFrameReply = std::sync::mpsc::SyncSender<anyhow::Result<Vec<u8>>>;

fn gpu_frame_dispatch_done(
    replies: &mut HashMap<usize, GpuFrameReply>,
    done: Vec<(usize, Vec<u8>)>,
) {
    for (id, pam) in done {
        if let Some(reply) = replies.remove(&id) {
            let _ = reply.send(Ok(pam));
        }
    }
}

fn gpu_frame_dispatch_failed(
    pump: &mut crate::gpu::FramePump,
    replies: &mut HashMap<usize, GpuFrameReply>,
) {
    for (id, msg) in pump.take_failed() {
        if let Some(reply) = replies.remove(&id) {
            let _ = reply.send(Err(anyhow::anyhow!(msg)));
        }
    }
}

fn gpu_frame_submit_job(
    pump: &mut crate::gpu::FramePump,
    replies: &mut HashMap<usize, GpuFrameReply>,
    job: GpuFrameJob,
) {
    match pump.submit_codec(
        job.id,
        &job.rgba,
        job.width,
        job.height,
        &job.params,
        job.transfer,
        Some(&job.matrix),
    ) {
        Ok(done) => {
            gpu_frame_dispatch_done(replies, done);
            replies.insert(job.id, job.reply);
        }
        Err(e) => {
            let _ = job.reply.send(Err(e));
        }
    }
}

/// GPU 帧泵线程：独占 `FramePump`。请求不是严格同步的——把已入队的提交一并喂给泵，
/// 满槽时由 `submit_codec` 逐出最早帧；短时间没有新提交后 flush 剩余在途帧。
fn gpu_frame_worker(
    mut pump: crate::gpu::FramePump,
    rx: std::sync::mpsc::Receiver<GpuFrameJob>,
) {
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;
    // 静默阈值：小于单帧 PNG 解码/HTTP 往返的量级，仅用于攒批与收尾（不阻塞吞吐）。
    const IDLE_FLUSH: Duration = Duration::from_millis(3);
    let mut replies: HashMap<usize, GpuFrameReply> = HashMap::new();

    fn submit_batch(
        pump: &mut crate::gpu::FramePump,
        replies: &mut HashMap<usize, GpuFrameReply>,
        first: GpuFrameJob,
        rx: &std::sync::mpsc::Receiver<GpuFrameJob>,
    ) {
        gpu_frame_submit_job(pump, replies, first);
        while let Ok(job) = rx.try_recv() {
            gpu_frame_submit_job(pump, replies, job);
        }
        gpu_frame_dispatch_failed(pump, replies);
    }

    'outer: loop {
        // 阻塞等首个任务；通道关闭（服务生命周期结束）则收尾退出。
        let first = match rx.recv() {
            Ok(j) => j,
            Err(_) => break,
        };
        submit_batch(&mut pump, &mut replies, first, &rx);
        while pump.pending() > 0 {
            match rx.recv_timeout(IDLE_FLUSH) {
                Ok(job) => submit_batch(&mut pump, &mut replies, job, &rx),
                Err(RecvTimeoutError::Timeout) => {
                    let done = pump.flush();
                    gpu_frame_dispatch_done(&mut replies, done);
                    gpu_frame_dispatch_failed(&mut pump, &mut replies);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let done = pump.flush();
                    gpu_frame_dispatch_done(&mut replies, done);
                    gpu_frame_dispatch_failed(&mut pump, &mut replies);
                    break 'outer;
                }
            }
        }
    }
    // 通道已关闭：确保无在途任务遗留。
    let done = pump.flush();
    gpu_frame_dispatch_done(&mut replies, done);
    gpu_frame_dispatch_failed(&mut pump, &mut replies);
    for (_, reply) in replies.drain() {
        let _ = reply.send(Err(anyhow::anyhow!("GPU 帧泵已关闭")));
    }
}

// ============================================================
//  JSON 契约（← Models.kt 字段名逐一对齐）
// ============================================================

#[derive(Deserialize, Default, Clone)]
struct JsonSettings {
    #[serde(default, rename = "hdrIntensity")]
    hdr_intensity: Option<f64>,
    #[serde(default, rename = "fineTuneBrightness")]
    #[allow(dead_code)] // 契约字段：Kotlin 旧语义（微调明暗已移除，png/jpg 路径不再使用）
    fine_tune_brightness: Option<f64>,
    #[serde(default, rename = "gamma")]
    gamma: Option<f64>,
    #[serde(default, rename = "rgbAdjustment")]
    rgb_adjustment: Option<JsonRgb>,
    #[serde(default, rename = "outputFormat")]
    output_format: Option<String>,
    #[serde(default, rename = "quality")]
    quality: Option<f64>,
    #[serde(default, rename = "primarySrgb")]
    primary_srgb: bool,
    #[serde(default, rename = "whiteNits")]
    white_nits: Option<f64>,
    #[serde(default, rename = "peakNits")]
    peak_nits: Option<f64>,
    #[serde(default, rename = "rolloff")]
    rolloff: Option<f64>,
    /// 图片页「全局亮度」（尼特，SDR 白 y=1 目标输出亮度）：给出时只换算成旧 rolloff 参数；视频不使用
    #[serde(default, rename = "globalBrightnessNits")]
    global_brightness_nits: Option<f64>,
    #[serde(default, rename = "imageGamma")]
    image_gamma: Option<f64>,
    #[serde(default, rename = "gainScale")]
    gain_scale: Option<u32>,
    #[serde(default, rename = "outputGamut")]
    output_gamut: Option<String>,
    #[serde(default, rename = "gamutExpand")]
    gamut_expand: Option<f64>,
    #[serde(default, rename = "inputTransfer")]
    input_transfer: Option<String>,
    #[serde(default, rename = "inputPrimaries")]
    input_primaries: Option<String>,
}

#[derive(Deserialize, Default, Clone)]
struct JsonRgb {
    #[serde(default, rename = "red")]
    red: Option<f64>,
    #[serde(default, rename = "green")]
    green: Option<f64>,
    #[serde(default, rename = "blue")]
    blue: Option<f64>,
}

impl JsonSettings {
    /// → Settings。默认值与 Kotlin `ConversionSettings` 一致：
    /// peak=500（与 CLI/UI 一致）、white=203、gamma=0.9、hdrIntensity=1.18、
    /// rgb=0.96/1/1、quality=1.0、outputFormat=png。
    fn to_settings(&self) -> Settings {
        Settings {
            peak_nits: self.peak_nits.unwrap_or(500.0),
            white_nits: self.white_nits.unwrap_or(203.0),
            gamma: self.gamma.unwrap_or(0.9),
            rolloff: self.rolloff.unwrap_or(0.45).clamp(0.0, 1.0),
            global_brightness_nits: self.global_brightness_nits.filter(|v| v.is_finite()),
            image_gamma: self.image_gamma.unwrap_or(1.0).clamp(0.1, 2.0),
            gain_scale: match self.gain_scale.unwrap_or(1) {
                2 => 2,
                4 => 4,
                _ => 1,
            },
            output_gamut: self.output_gamut.clone(),
            rgb: RgbAdjustment {
                red: self
                    .rgb_adjustment
                    .as_ref()
                    .and_then(|r| r.red)
                    .unwrap_or(0.96),
                green: self
                    .rgb_adjustment
                    .as_ref()
                    .and_then(|r| r.green)
                    .unwrap_or(1.0),
                blue: self
                    .rgb_adjustment
                    .as_ref()
                    .and_then(|r| r.blue)
                    .unwrap_or(1.0),
            },
            quality: self.quality.unwrap_or(1.0),
            primary_srgb: self.primary_srgb,
            // Kotlin 默认 hdrIntensity=1.18（增益图 EV）；CLI 的 None=峰值联动仅限 CLI
            hdr_intensity: Some(self.hdr_intensity.unwrap_or(1.18)),
            icc_path: None,
            // 输入信号解读（内容区参数，P1）：None/'srgb'+None/'709' = 默认（回归安全）
            input_transfer: self.input_transfer.clone(),
            input_primaries: self.input_primaries.clone(),
            // 输出色域拓展（仅 png/jpg_icc）：缺省 1.0 = 满色域映射（与 CLI 默认一致）
            gamut_expand: self.gamut_expand.unwrap_or(1.0).clamp(0.0, 1.0),
        }
    }

    fn output_format(&self) -> OutputFormat {
        self.output_format
            .as_deref()
            .and_then(|s| OutputFormat::parse(s).ok())
            .unwrap_or(OutputFormat::Png)
    }
}

#[derive(Deserialize)]
struct ConvertReq {
    #[serde(rename = "inputPath")]
    input_path: String,
    #[serde(default, rename = "outputPath")]
    output_path: Option<String>,
    #[serde(default)]
    settings: Option<JsonSettings>,
}

#[derive(Deserialize)]
struct PreviewReq {
    #[serde(rename = "inputPath")]
    input_path: String,
    #[serde(default)]
    settings: Option<JsonSettings>,
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Deserialize)]
struct VideoFrameReq {
    #[serde(rename = "inputPath")]
    input_path: String,
    #[serde(default)]
    settings: Option<JsonSettings>,
    #[serde(default)]
    peak: Option<f64>,
    #[serde(default, rename = "outputPath")]
    output_path: Option<String>,
}

#[derive(Deserialize, Clone)]
struct BatchJob {
    #[serde(rename = "inputPath")]
    input_path: String,
    #[serde(default, rename = "outputPath")]
    output_path: Option<String>,
    #[serde(default)]
    settings: Option<JsonSettings>,
}

#[derive(Deserialize)]
struct BatchConvertReq {
    #[serde(default)]
    jobs: Vec<BatchJob>,
    #[serde(default, rename = "maxConcurrent")]
    max_concurrent: Option<usize>,
}

#[derive(Deserialize)]
struct BatchCancelReq {
    #[serde(default, rename = "inputPaths")]
    input_paths: Vec<String>,
}

// 响应（字段名与 Kotlin 完全一致——camelCase）
#[derive(Serialize)]
struct ConvertResp {
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none", rename = "outputPath")]
    output_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "outputFormat")]
    output_format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "detectedColorSpace")]
    detected_color_space: Option<String>,
}

#[derive(Serialize)]
struct PreviewResp {
    #[serde(skip_serializing_if = "Option::is_none", rename = "dataUrl")]
    data_url: Option<String>,
    width: u32,
    height: u32,
    #[serde(skip_serializing_if = "Option::is_none", rename = "aspectRatio")]
    aspect_ratio: Option<f64>,
}

#[derive(Serialize)]
struct VideoFrameResp {
    ok: bool,
    width: i32,
    height: i32,
}

#[derive(Serialize)]
struct BatchJobResult {
    #[serde(rename = "inputPath")]
    input_path: String,
    #[serde(skip_serializing_if = "Option::is_none", rename = "outputPath")]
    output_path: Option<String>,
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

#[derive(Serialize)]
struct BatchConvertResp {
    results: Vec<BatchJobResult>,
    #[serde(rename = "successCount")]
    success_count: usize,
    #[serde(rename = "failCount")]
    fail_count: usize,
}

#[derive(Serialize)]
struct BatchProgressResp {
    total: usize,
    done: usize,
    failed: usize,
    current: String,
    message: String,
    running: bool,
    statuses: HashMap<String, String>,
}

// ============================================================
//  处理器
// ============================================================

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok", "message": "HDR Converter Backend is running" }))
}

async fn progress(State(st): State<Shared>) -> Json<serde_json::Value> {
    let p = st.single.lock().unwrap();
    Json(serde_json::json!({
        "value": p.value,
        "active": p.active,
        "message": p.message,
    }))
}

async fn status(State(_st): State<Shared>) -> Json<serde_json::Value> {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let capacity = (threads / 2 + 1).max(1);
    // 与 /video-frame 实际可用路径一致：只有 GPU 帧泵真正就绪（feature + DLL + codec 符号 +
    // HDRCONV_GPU=1）才上报 cuda；否则如实上报 cpu，前端徽标/提示不会误报。
    let gpu_active = gpu_frame_service().is_some();
    Json(serde_json::json!({
        "method": if gpu_active { "cuda" } else { "cpu" },
        "threads": threads.to_string(),
        "capacity": capacity.to_string(),
        "active": 0,
        "gpuName": if gpu_active { "NVIDIA GPU (CUDA)" } else { "" },
        "message": if gpu_active {
            "CUDA 加速（GPU 帧泵 + 图片 CUDA 内核）".to_string()
        } else {
            format!("CPU 多线程（{threads} 核）")
        },
    }))
}

async fn convert(State(st): State<Shared>, Json(req): Json<ConvertReq>) -> Response {
    let input = PathBuf::from(&req.input_path);
    if st.single_cancel.swap(false, Ordering::SeqCst) {
        return Json(ConvertResp {
            success: false,
            output_path: req.output_path.clone(),
            output_format: req.settings.as_ref().map(|s| s.output_format().to_string()),
            message: Some("已取消".into()),
            detected_color_space: None,
        })
        .into_response();
    }
    let settings = req
        .settings
        .as_ref()
        .map(|s| s.to_settings())
        .unwrap_or_else(|| JsonSettings::default().to_settings());
    let format = req
        .settings
        .as_ref()
        .map(|s| s.output_format())
        .unwrap_or(OutputFormat::Png);
    let ext = if format == OutputFormat::Png {
        ".png"
    } else {
        ".jpg"
    };
    let out = req
        .output_path
        .clone()
        .unwrap_or_else(|| format!("output{ext}"));
    let out = if out.to_lowercase().ends_with(&format!("{ext}")) {
        out
    } else {
        format!("{out}{ext}")
    };

    let out_res = out.clone();
    let st_work = st.clone();
    let outer =
        match tokio::task::spawn_blocking(move || -> anyhow::Result<(String, String, String)> {
            st_work.single.lock().unwrap().active = true;
            st_work.single.lock().unwrap().message = "读取图片".into();
            let detected = colorspace::detect(&input);
            let img = convert::read_image_rgba(&input)?;
            st_work.single.lock().unwrap().message = "开始编码".into();
            let bytes = crate::encode_image_bytes(&img, &settings, format, Some(&detected))?;
            std::fs::write(&out_res, bytes)?;
            Ok((out_res, format.to_string(), detected.space.to_string()))
        })
        .await
        {
            Ok(r) => r,
            Err(e) => {
                return Json(ConvertResp {
                    success: false,
                    output_path: Some(out),
                    output_format: Some(format.to_string()),
                    message: Some(format!("转换失败: {e:#}")),
                    detected_color_space: None,
                })
                .into_response();
            }
        };
    st.single.lock().unwrap().active = false;
    st.single.lock().unwrap().value = 1.0;
    match outer {
        Ok((path, fmt, cs)) => Json(ConvertResp {
            success: true,
            output_path: Some(path),
            output_format: Some(fmt),
            message: Some("转换完成，输出已保存".into()),
            detected_color_space: Some(cs),
        })
        .into_response(),
        Err(e) => Json(ConvertResp {
            success: false,
            output_path: Some(out),
            output_format: Some(format.to_string()),
            message: Some(format!("{e:#}")),
            detected_color_space: None,
        })
        .into_response(),
    }
}

async fn cancel(State(st): State<Shared>) -> Json<serde_json::Value> {
    st.single_cancel.store(true, Ordering::SeqCst);
    Json(serde_json::json!({ "ok": "true" }))
}

async fn preview(State(st): State<Shared>, Json(req): Json<PreviewReq>) -> Response {
    let input = PathBuf::from(&req.input_path);
    let settings = req
        .settings
        .as_ref()
        .map(|s| s.to_settings())
        .unwrap_or_else(|| JsonSettings::default().to_settings());
    let mode = req.mode.clone().unwrap_or_default();
    let format = req
        .settings
        .as_ref()
        .map(|s| s.output_format())
        .unwrap_or(OutputFormat::Png);

    let result =
        tokio::task::spawn_blocking(move || -> anyhow::Result<(Vec<u8>, u32, u32, String)> {
            let img = convert::read_image_for_preview(&input, 0.5)?;
            let (w, h) = (img.width, img.height);
            let mime;
            let bytes = if mode == "videoDirect" {
                // 视频直接转预览：与视频输出一致的 Rec.2020/PQ（曝光=峰值）
                mime = "image/jpeg".to_string();
                let white = settings.white_nits;
                let peak = (settings.peak_nits / white).max(1.0);
                let rgba = ultra_hdr::video_direct_preview_rgba(
                    &img.pixels,
                    img.width,
                    img.height,
                    &settings,
                    peak,
                    white,
                );
                let rgb_img = convert::ImageData {
                    pixels: rgba,
                    width: w,
                    height: h,
                };
                let jpeg = convert::encode_jpeg_bytes(&rgb_img, settings.quality.clamp(0.1, 1.0))?;
                crate::icc::inject_icc_into_jpeg(&jpeg, &crate::resolve_icc(&settings)?)?
            } else {
                let bytes = crate::encode_image_bytes(&img, &settings, format, None)?;
                mime = if format == OutputFormat::Png {
                    "image/png"
                } else {
                    "image/jpeg"
                }
                .to_string();
                bytes
            };
            Ok((bytes, w, h, mime))
        })
        .await;
    st.single.lock().unwrap().active = false;

    match result {
        Ok(Ok((bytes, w, h, mime))) => {
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            Json(PreviewResp {
                data_url: Some(format!("data:{mime};base64,{b64}")),
                width: w,
                height: h,
                aspect_ratio: Some(w as f64 / h.max(1) as f64),
            })
            .into_response()
        }
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "预览失败" })),
        )
            .into_response(),
    }
}

async fn video_frame(State(_st): State<Shared>, Json(req): Json<VideoFrameReq>) -> Response {
    let input = PathBuf::from(&req.input_path);
    let settings = req
        .settings
        .as_ref()
        .map(|s| s.to_settings())
        .unwrap_or_else(|| JsonSettings::default().to_settings());
    let peak = req.peak.unwrap_or(8.0);
    let output_path = req.output_path.clone();

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<u8>> {
        let img = convert::read_image_rgba(&input)?;
        // GPU 帧泵：仅当亮度域伽马为默认 1.0（GPU B 曲线内核的 tone_gain 固定 gamma=1.0；
        // 非 1.0 时与 CPU/预览公式不同，必须走 CPU）且服务可用。
        // 输入传递函数/色域（HLG/PQ/…、709/2020/P3/…）通过 codec 扩展原样交给 GPU。
        if (settings.image_gamma - 1.0).abs() < 1e-12 {
            if let Some(svc) = gpu_frame_service() {
                let exposure = peak.max(1e-6);
                let norm_peak = peak.max(1e-6);
                let rolloff = settings.rolloff.clamp(0.0, 1.0);
                let params = [
                    exposure,
                    settings.gamma,
                    settings.rgb.red,
                    settings.rgb.green,
                    settings.rgb.blue,
                    norm_peak,
                    rolloff,
                ];
                let codec = colorspace::InputCodec::from_settings(&settings);
                let transfer = codec.transfer_code();
                let matrix = codec.matrix().unwrap_or([
                    1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0,
                ]);
                let (w, h) = (img.width, img.height);
                match svc.reconstruct(img.pixels, w, h, params, transfer, matrix) {
                    Ok(pam) => return Ok(pam),
                    Err(e) => {
                        // 单帧 GPU 失败（驱动/显存等）→ 重新读帧回退 CPU，不中断整段转换。
                        eprintln!(
                            "[gpu] /video-frame GPU 重建失败，回退 CPU（{}）: {e:#}",
                            input.display()
                        );
                        let again = convert::read_image_rgba(&input)?;
                        return ultra_hdr::reconstruct_linear_hdr_transform(
                            &again.pixels,
                            again.width,
                            again.height,
                            &settings,
                            peak,
                        );
                    }
                }
            }
        }
        // 视频逐帧统一单层色调映射（曝光=peak=峰值/白点；亮度 B 曲线 + settings.rolloff 滚降，
        // 无自动伽马；对应 JS 固定 transform 链路）
        ultra_hdr::reconstruct_linear_hdr_transform(
            &img.pixels,
            img.width,
            img.height,
            &settings,
            peak,
        )
    })
    .await;

    match result {
        Ok(Ok(pam)) => {
            if let Some(out_path) = output_path {
                // 兼容旧协议：直写 PAM 文件并回 JSON
                let p = Path::new(&out_path);
                if let Some(parent) = p.parent() {
                    std::fs::create_dir_all(parent).ok();
                }
                if std::fs::write(p, &pam).is_ok() {
                    Json(VideoFrameResp {
                        ok: true,
                        width: -1,
                        height: -1,
                    })
                    .into_response()
                } else {
                    (StatusCode::INTERNAL_SERVER_ERROR, "写入失败").into_response()
                }
            } else {
                // 默认：原始 PAM 字节（application/octet-stream）
                (
                    [(axum::http::header::CONTENT_TYPE, "application/octet-stream")],
                    pam,
                )
                    .into_response()
            }
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("逐帧重建失败: {e:#}"),
        )
            .into_response(),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "逐帧重建失败").into_response(),
    }
}

async fn batch_convert(State(st): State<Shared>, Json(req): Json<BatchConvertReq>) -> Response {
    let jobs = req.jobs;
    let total = jobs.len();
    *st.batch.lock().unwrap() = BatchState {
        total,
        running: !jobs.is_empty(),
        ..Default::default()
    };
    if jobs.is_empty() {
        return Json(BatchConvertResp {
            results: vec![],
            success_count: 0,
            fail_count: 0,
        })
        .into_response();
    }

    let cancel_list = st.batch_cancel.lock().unwrap().clone();
    // 有界并发（对齐 Kotlin：默认 核心数/2+1，可 maxConcurrent 覆盖）
    let concurrency = req
        .max_concurrent
        .unwrap_or_else(|| {
            let c = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4);
            (c / 2 + 1).max(1)
        })
        .max(1);
    let sem = Arc::new(tokio::sync::Semaphore::new(concurrency));

    let mut handles = Vec::with_capacity(total);
    for job in jobs {
        let st = st.clone();
        let cancel_list = cancel_list.clone();
        let sem = sem.clone();
        handles.push(tokio::spawn(async move {
            let _permit = sem.acquire().await.unwrap();
            if cancel_list.iter().any(|p| p == &job.input_path) {
                return BatchJobResult {
                    input_path: job.input_path.clone(),
                    output_path: job.output_path.clone(),
                    success: false,
                    message: Some("已取消".into()),
                };
            }
            {
                let mut b = st.batch.lock().unwrap();
                b.current = job.input_path.clone();
                b.statuses.insert(job.input_path.clone(), "running".into());
            }
            // 内联转换（与 /convert 相同的 settings/输出名逻辑）
            let input = PathBuf::from(&job.input_path);
            let settings = job
                .settings
                .as_ref()
                .map(|s| s.to_settings())
                .unwrap_or_else(|| JsonSettings::default().to_settings());
            let format = job
                .settings
                .as_ref()
                .map(|s| s.output_format())
                .unwrap_or(OutputFormat::Jpg);
            let ext = if format == OutputFormat::Png {
                ".png"
            } else {
                ".jpg"
            };
            let out = job
                .output_path
                .clone()
                .unwrap_or_else(|| format!("output{ext}"));
            let out = if out.to_lowercase().ends_with(ext) {
                out
            } else {
                format!("{out}{ext}")
            };
            let out_for = out.clone();
            let label = job.input_path.clone();
            let r = tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
                let detected = colorspace::detect(&input);
                let img = convert::read_image_rgba(&input)?;
                let bytes = crate::encode_image_bytes(&img, &settings, format, Some(&detected))?;
                std::fs::write(&out_for, bytes)?;
                Ok(out_for)
            })
            .await;
            let res = match r {
                Ok(Ok(p)) => BatchJobResult {
                    input_path: label,
                    output_path: Some(p),
                    success: true,
                    message: Some("转换完成，输出已保存".into()),
                },
                Ok(Err(e)) => BatchJobResult {
                    input_path: label,
                    output_path: Some(out),
                    success: false,
                    message: Some(format!("{e:#}")),
                },
                Err(e) => BatchJobResult {
                    input_path: label,
                    output_path: Some(out),
                    success: false,
                    message: Some(format!("任务失败: {e}")),
                },
            };
            {
                let mut b = st.batch.lock().unwrap();
                if res.success {
                    b.done += 1;
                } else {
                    b.failed += 1;
                }
                b.statuses.insert(
                    res.input_path.clone(),
                    if res.success {
                        "done".into()
                    } else {
                        "failed".into()
                    },
                );
            }
            res
        }));
    }
    let mut results = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(r) = h.await {
            results.push(r);
        }
    }
    st.batch.lock().unwrap().running = false;
    let success_count = results.iter().filter(|r| r.success).count();
    let fail_count = results.len() - success_count;
    Json(BatchConvertResp {
        results,
        success_count,
        fail_count,
    })
    .into_response()
}

async fn batch_cancel(
    State(st): State<Shared>,
    Json(req): Json<BatchCancelReq>,
) -> Json<serde_json::Value> {
    *st.batch_cancel.lock().unwrap() = req.input_paths;
    Json(serde_json::json!({ "ok": "true" }))
}

async fn batch_progress(State(st): State<Shared>) -> Json<BatchProgressResp> {
    let b = st.batch.lock().unwrap();
    Json(BatchProgressResp {
        total: b.total,
        done: b.done,
        failed: b.failed,
        current: b.current.clone(),
        message: b.message.clone(),
        running: b.running,
        statuses: b.statuses.clone(),
    })
}

// ============================================================
//  入口
// ============================================================

/// 启动 HTTP 服务（端口 None → 自动选可用端口，与 Kotlin findAvailablePort 一致）。
pub async fn serve(host: &str, port: Option<u16>) -> anyhow::Result<()> {
    let state: Shared = Arc::new(ServerState::default());

    let app = Router::new()
        .route("/health", get(health))
        .route("/progress", get(progress))
        .route("/status", get(status))
        .route("/batch/progress", get(batch_progress))
        .route("/convert", post(convert))
        .route("/cancel", post(cancel))
        .route("/preview", post(preview))
        .route("/video-frame", post(video_frame))
        .route("/batch/convert", post(batch_convert))
        .route("/batch/cancel", post(batch_cancel))
        .with_state(state);

    let listener = if let Some(p) = port {
        let addr = format!("{host}:{p}");
        TcpListener::bind(&addr).await.with_context_anyhow(&addr)?
    } else {
        TcpListener::bind(format!("{host}:0"))
            .await
            .with_context_anyhow(host)?
    };
    let actual = listener.local_addr()?.port();
    // 与 Kotlin 相同的端口行格式（main.js / backend_test_util 用正则解析）
    println!("HDR_BACKEND_PORT:{actual}");
    axum::serve(listener, app).await?;
    Ok(())
}

trait WithContextAnyhow<T> {
    fn with_context_anyhow(self, what: &str) -> anyhow::Result<T>;
}

impl<T, E: std::fmt::Display> WithContextAnyhow<T> for Result<T, E> {
    fn with_context_anyhow(self, what: &str) -> anyhow::Result<T> {
        self.map_err(|e| anyhow::anyhow!("监听 {what} 失败: {e}"))
    }
}
