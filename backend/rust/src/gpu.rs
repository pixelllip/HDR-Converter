//! ← HdrGpuJni.kt + backend/cuda（hdr_gpu_jni.cu 内核）：GPU 加速（可选，feature "gpu"）。
//!
//! ## 接入（2026-08 已完成 CUDA 侧；2026-10 同步图片 B 曲线/色域拓展/输出色域）
//! 新增 `backend/cuda/jni/hdr_gpu_ffi.cu`（include hdr_gpu_jni.cu 全部内核）导出纯 C ABI：
//! 构建 `jni/build_ffi.bat`（nvcc，需 CUDA Toolkit + JDK jni.h + VS）→ `backend/cuda/hdr_gpu_ffi.dll`。
//! 本模块经 libloading 加载该 DLL（`hdr_ffi_*`），覆盖加速点：
//!   apply_hdr_rec2020_pq_v2（png/jpg_icc 像素链路：明度 B 曲线 + 输出色域 + Oklab 色域拓展）、
//!   compute_gainmap_bcurve（Ultra HDR 增益图：B 曲线 + 局部镜面高光 top-hat）、
//!   apply_hdr_transform（legacy）、srgb_to_p3、reconstruct_transform16（视频逐帧单层色调映射）、
//!   reconstruct_transform16_rolloff_codec / frame_submit_rolloff_codec（视频逐帧 B 曲线 + 滚降 +
//!   任意输入解读：传递函数 EOTF + 输入色域→709 矩阵，Electron GUI 的 HLG/PQ 输入也可走 GPU）。
//!
//! ## 启用与精度
//! - 默认构建（无 feature）→ CPU；`cargo build --features gpu` 编译绑定；
//!   运行时需 DLL 可加载 **且** 环境变量 `HDRCONV_GPU=1`（显式选择，避免破坏 CPU 基准对齐）。
//! - GPU 内核为 **float32**（Kotlin CPU 为 float64）→ 输出可能与 CPU 差 ±1（8-bit）或 ±几十（16-bit）；
//!   保持默认 CPU 走逐位对齐契约，GPU 作为速度优先选项（见 tests 的 GPU==CPU 对照测量）。
//! - **图片入口输入解读固定 sRGB / BT.709**：`InputCodec` 非默认（PQ/HLG/其它输入色域）时两个
//!   图片入口直接返回 `None`，由 CPU 重建，避免 GPU 用错 EOTF/矩阵。
//!   视频入口（`_codec`）接受 `InputCodec::transfer_code()` + `matrix()`，支持全部输入解读。
//! - **ABI 版本**：图片两个入口用 `_v2` / `_bcurve` 新符号；旧 DLL 缺符号 → 对应入口回退 CPU
//!   （其它 GPU 入口不受影响），不会把旧签名参数当新签名误读。

#[cfg(feature = "gpu")]
use std::ffi::c_int;
#[cfg(feature = "gpu")]
use std::sync::OnceLock;

use crate::convert::ImageData;
use crate::models::Settings;

/// C ABI 契约（backend/cuda/jni/hdr_gpu_ffi.cu，全部 `extern "C"`、`__declspec(dllexport)`）。
///
/// ```c
/// int   hdr_ffi_init(int backend);
/// void  hdr_ffi_cleanup();
/// const char* hdr_ffi_error();
/// int   hdr_ffi_backend();
/// int   hdr_ffi_srgb_to_p3(const unsigned char* rgba, int w, int h, unsigned char* out);
/// int   hdr_ffi_compute_gainmap(const unsigned char* rgba, int w, int h,
///                               double hdrIntensity, double gamma, unsigned char* gm8, double* outMinMax);
/// int   hdr_ffi_compute_gainmap_bcurve(const unsigned char* rgba, int w, int h,
///                                      double peakNits, double whiteNits,
///                                      double rolloff, double imageGamma,
///                                      unsigned char* gm8, double* outMinMax);
/// int   hdr_ffi_apply_hdr_transform(const unsigned char* rgba, int w, int h,
///                                   double totalExposure, double gamma,
///                                   double rAdj, double gAdj, double bAdj, unsigned char* out);
/// int   hdr_ffi_apply_hdr_rec2020_pq_v2(const unsigned char* rgba, int w, int h,
///                                       double peakNits, double whiteNits,
///                                       double rolloff, double imageGamma,
///                                       int outGamut, double gamutExpand,
///                                       const float* expandTable, int nL, int nH,
///                                       unsigned char* out);
/// int   hdr_ffi_reconstruct_transform16(const unsigned char* rgba, int w, int h,
///                                       double exposure, double gamma,
///                                       double rAdj, double gAdj, double bAdj, double peak, unsigned char* out);
/// int   hdr_ffi_reconstruct_transform16_rolloff(const unsigned char* rgba, int w, int h,
///                                       double exposure, double gamma,
///                                       double rAdj, double gAdj, double bAdj, double peak,
///                                       double rolloff, unsigned char* out);
/// int   hdr_ffi_frame_submit_rolloff(int slot, const unsigned char* rgba, int mode,
///                                    const double* params, int nparams);
/// int   hdr_ffi_reconstruct_transform16_rolloff_codec(const unsigned char* rgba, int w, int h,
///                                    double exposure, double gamma, double rAdj, double gAdj, double bAdj,
///                                    double peak, double rolloff, int transfer, const double* matrix9,
///                                    unsigned char* out);
/// int   hdr_ffi_frame_submit_rolloff_codec(int slot, const unsigned char* rgba, int mode,
///                                    const double* params, int nparams, int transfer,
///                                    const double* matrix9);
/// ```

#[cfg(feature = "gpu")]
pub mod bindings {
    use libloading::Library;
    use std::ffi::{CStr, c_char, c_int};

    type InitFn = unsafe extern "C" fn(c_int) -> c_int;
    type CleanupFn = unsafe extern "C" fn();
    type ErrorFn = unsafe extern "C" fn() -> *const c_char;
    type BackendFn = unsafe extern "C" fn() -> c_int;
    type SrgbToP3Fn = unsafe extern "C" fn(*const u8, c_int, c_int, *mut u8) -> c_int;
    type ComputeGainMapFn =
        unsafe extern "C" fn(*const u8, c_int, c_int, f64, f64, *mut u8, *mut f64) -> c_int;
    type ApplyTransformFn =
        unsafe extern "C" fn(*const u8, c_int, c_int, f64, f64, f64, f64, f64, *mut u8) -> c_int;
    type ApplyRec2020PqFn = unsafe extern "C" fn(
        *const u8,
        c_int,
        c_int,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
        *mut u8,
    ) -> c_int;
    type Reconstruct16FullFn = unsafe extern "C" fn(
        *const u8,
        c_int,
        c_int,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
        *mut u8,
    ) -> c_int;
    /// 视频逐帧 16-bit（亮度 B 曲线 + 白点滚降）：在旧签名末尾多一个 rolloff
    type Reconstruct16RolloffFn = unsafe extern "C" fn(
        *const u8,
        c_int,
        c_int,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
        *mut u8,
    ) -> c_int;
    /// 图片 ICC 链路 v2：B 曲线 + 输出色域 + 色域拓展（查表由 Rust 预计算后上传）
    type ApplyRec2020PqV2Fn = unsafe extern "C" fn(
        *const u8,
        c_int,
        c_int,
        f64,
        f64,
        f64,
        f64,
        c_int,
        f64,
        *const f32,
        c_int,
        c_int,
        *mut u8,
    ) -> c_int;
    /// Ultra HDR 增益图 v2：B 曲线 + 局部镜面高光 top-hat
    type ComputeGainMapBcurveFn =
        unsafe extern "C" fn(*const u8, c_int, c_int, f64, f64, f64, f64, *mut u8, *mut f64) -> c_int;
    // 异步帧管线（视频逐帧；pinned 双缓冲 + 每槽 stream）
    type FramePrepareFn = unsafe extern "C" fn(c_int, c_int, c_int) -> c_int;
    type FrameSubmitFn = unsafe extern "C" fn(c_int, *const u8, c_int, *const f64, c_int) -> c_int;
    type FrameSubmitRolloffFn =
        unsafe extern "C" fn(c_int, *const u8, c_int, *const f64, c_int) -> c_int;
    /// 视频逐帧 + 输入解读（codec）：在 rolloff 之后追加 transfer 编码与可空 3×3 矩阵。
    type Reconstruct16RolloffCodecFn = unsafe extern "C" fn(
        *const u8,
        c_int,
        c_int,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
        c_int,
        *const f64,
        *mut u8,
    ) -> c_int;
    type FrameSubmitRolloffCodecFn = unsafe extern "C" fn(
        c_int,
        *const u8,
        c_int,
        *const f64,
        c_int,
        c_int,
        *const f64,
    ) -> c_int;
    type FrameWaitFn = unsafe extern "C" fn(c_int, *mut u8) -> c_int;
    type FrameReleaseFn = unsafe extern "C" fn(c_int);

    /// GPU 句柄（进程内单例）。存裸函数指针（解引用自 Symbol），`_lib` 保持 DLL 存活。
    pub struct Gpu {
        _lib: Library,
        #[allow(dead_code)]
        init: InitFn,
        cleanup: CleanupFn,
        error: ErrorFn,
        backend_fn: BackendFn,
        srgb_to_p3: SrgbToP3Fn,
        #[allow(dead_code)] // 旧增益图内核（Kotlin JNI 兼容）；Rust 改用下面的 _bcurve
        compute_gainmap: ComputeGainMapFn,
        #[allow(dead_code)] // legacy applyHdrTransform（sRGB 输出），当前管线未用
        apply_transform: ApplyTransformFn,
        #[allow(dead_code)] // 旧 RGB×曝光内核（Kotlin JNI 兼容）；Rust 改用下面的 v2
        apply_rec2020_pq: ApplyRec2020PqFn,
        /// v2 入口（可选：旧 DLL 无此符号 → 图片 ICC 链路回退 CPU，其它入口照常）
        apply_rec2020_pq_v2: Option<ApplyRec2020PqV2Fn>,
        /// 增益图 B 曲线入口（可选，同上）
        compute_gainmap_bcurve: Option<ComputeGainMapBcurveFn>,
        reconstruct_transform16: Reconstruct16FullFn,
        /// 视频 B 曲线 + 滚降入口（可选：旧 DLL 无此符号 → 视频 GPU 入口回退 CPU）
        reconstruct_transform16_rolloff: Option<Reconstruct16RolloffFn>,
        frame_prepare: FramePrepareFn,
        #[allow(dead_code)] // 旧帧入口（无滚降，Kotlin JNI 兼容）；Rust 走 frame_submit_rolloff
        frame_submit: FrameSubmitFn,
        /// 视频帧管线 B 曲线 + 滚降入口（可选，同上）
        frame_submit_rolloff: Option<FrameSubmitRolloffFn>,
        /// 视频逐帧输入解读扩展（可选：旧 DLL 缺符号 → 视频 GPU 入口回退 CPU）
        reconstruct_transform16_rolloff_codec: Option<Reconstruct16RolloffCodecFn>,
        frame_submit_rolloff_codec: Option<FrameSubmitRolloffCodecFn>,
        frame_wait: FrameWaitFn,
        frame_release_fn: FrameReleaseFn,
    }

    unsafe impl Send for Gpu {}
    unsafe impl Sync for Gpu {}

    fn get<T: Copy>(lib: &Library, name: &[u8]) -> Option<T> {
        unsafe { lib.get::<T>(name).ok().map(|s| *s) }
    }

    impl Gpu {
        pub fn try_load(dll_path: &str) -> Option<Self> {
            let lib = unsafe { Library::new(dll_path) }.ok()?;
            let init = get::<InitFn>(&lib, b"hdr_ffi_init")?;
            if unsafe { init(0) } != 0 {
                return None;
            }
            // 先取全部函数指针，再 move lib（结构体字段求值有顺序，不能先借用后 move）
            let cleanup = get(&lib, b"hdr_ffi_cleanup")?;
            let error = get(&lib, b"hdr_ffi_error")?;
            let backend_fn = get(&lib, b"hdr_ffi_backend")?;
            let srgb_to_p3 = get(&lib, b"hdr_ffi_srgb_to_p3")?;
            let compute_gainmap = get(&lib, b"hdr_ffi_compute_gainmap")?;
            let apply_transform = get(&lib, b"hdr_ffi_apply_hdr_transform")?;
            let apply_rec2020_pq = get(&lib, b"hdr_ffi_apply_hdr_rec2020_pq")?;
            // v2 符号：可选（旧 DLL 没有 → 对应入口回退 CPU，而不是整体禁用 GPU）
            let apply_rec2020_pq_v2 = get(&lib, b"hdr_ffi_apply_hdr_rec2020_pq_v2");
            let compute_gainmap_bcurve = get(&lib, b"hdr_ffi_compute_gainmap_bcurve");
            let reconstruct_transform16 = get(&lib, b"hdr_ffi_reconstruct_transform16")?;
            let reconstruct_transform16_rolloff =
                get(&lib, b"hdr_ffi_reconstruct_transform16_rolloff");
            let frame_prepare = get(&lib, b"hdr_ffi_frame_prepare")?;
            let frame_submit = get(&lib, b"hdr_ffi_frame_submit")?;
            let frame_submit_rolloff = get(&lib, b"hdr_ffi_frame_submit_rolloff");
            let reconstruct_transform16_rolloff_codec =
                get(&lib, b"hdr_ffi_reconstruct_transform16_rolloff_codec");
            let frame_submit_rolloff_codec =
                get(&lib, b"hdr_ffi_frame_submit_rolloff_codec");
            let frame_wait = get(&lib, b"hdr_ffi_frame_wait")?;
            let frame_release_fn = get(&lib, b"hdr_ffi_frame_release")?;
            Some(Gpu {
                _lib: lib,
                init,
                cleanup,
                error,
                backend_fn,
                srgb_to_p3,
                compute_gainmap,
                apply_transform,
                apply_rec2020_pq,
                apply_rec2020_pq_v2,
                compute_gainmap_bcurve,
                reconstruct_transform16,
                reconstruct_transform16_rolloff,
                frame_prepare,
                frame_submit,
                frame_submit_rolloff,
                reconstruct_transform16_rolloff_codec,
                frame_submit_rolloff_codec,
                frame_wait,
                frame_release_fn,
            })
        }

        pub fn error_message(&self) -> String {
            unsafe {
                let p = (self.error)();
                if p.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            }
        }

        pub fn backend(&self) -> c_int {
            unsafe { (self.backend_fn)() }
        }

        pub fn srgb_to_p3(&self, rgba: &[u8], w: u32, h: u32, out: &mut [u8]) -> bool {
            if rgba.len() as u64 != w as u64 * h as u64 * 4 {
                return false;
            }
            unsafe {
                (self.srgb_to_p3)(rgba.as_ptr(), w as c_int, h as c_int, out.as_mut_ptr()) == 0
            }
        }

        #[allow(dead_code)] // 旧增益图内核入口（Kotlin JNI 兼容）；Rust 改用 _bcurve
        pub fn compute_gainmap(
            &self,
            rgba: &[u8],
            w: u32,
            h: u32,
            hdr_intensity: f64,
            gamma: f64,
            gm8: &mut [u8],
            minmax: &mut [f64; 2],
        ) -> bool {
            if gm8.len() != w as usize * h as usize {
                return false;
            }
            unsafe {
                (self.compute_gainmap)(
                    rgba.as_ptr(),
                    w as c_int,
                    h as c_int,
                    hdr_intensity,
                    gamma,
                    gm8.as_mut_ptr(),
                    minmax.as_mut_ptr(),
                ) == 0
            }
        }

        /// 图片 ICC 链路 v2 是否可用（旧 DLL 无该符号 → false）
        pub fn supports_rec2020_pq_v2(&self) -> bool {
            self.apply_rec2020_pq_v2.is_some()
        }

        /// 图片 ICC 链路 v2：明度 B 曲线 + 输出色域 + 色域拓展（与 CPU `apply_hdr_rec2020_pq` 同式）。
        ///
        /// `table` 为 `convert::gamut_expand_f32` 产出的 33×65 查表（`None` 时不做拓展）。
        #[allow(clippy::too_many_arguments)]
        pub fn apply_hdr_rec2020_pq_v2(
            &self,
            rgba: &[u8],
            w: u32,
            h: u32,
            peak_nits: f64,
            white_nits: f64,
            rolloff: f64,
            image_gamma: f64,
            out_gamut: c_int,
            gamut_expand: f64,
            table: Option<(&[f32], c_int, c_int)>,
            out: &mut [u8],
        ) -> bool {
            if out.len() != rgba.len() {
                return false;
            }
            let f = match self.apply_rec2020_pq_v2 {
                Some(f) => f,
                None => return false,
            };
            let (tp, tnl, tnh) = match table {
                Some((t, nl, nh)) => (t.as_ptr(), nl, nh),
                None => (std::ptr::null(), 0, 0),
            };
            unsafe {
                f(
                    rgba.as_ptr(),
                    w as c_int,
                    h as c_int,
                    peak_nits,
                    white_nits,
                    rolloff,
                    image_gamma,
                    out_gamut,
                    gamut_expand,
                    tp,
                    tnl,
                    tnh,
                    out.as_mut_ptr(),
                ) == 0
            }
        }

        /// 增益图 B 曲线入口是否可用（旧 DLL 无该符号 → false）
        pub fn supports_gainmap_bcurve(&self) -> bool {
            self.compute_gainmap_bcurve.is_some()
        }

        /// Ultra HDR 增益图 v2（B 曲线 + 局部镜面高光）；输入需已下采样到目标分辨率。
        pub fn compute_gainmap_bcurve(
            &self,
            rgba: &[u8],
            w: u32,
            h: u32,
            peak_nits: f64,
            white_nits: f64,
            rolloff: f64,
            image_gamma: f64,
            gm8: &mut [u8],
            minmax: &mut [f64; 2],
        ) -> bool {
            if gm8.len() != w as usize * h as usize {
                return false;
            }
            let f = match self.compute_gainmap_bcurve {
                Some(f) => f,
                None => return false,
            };
            unsafe {
                f(
                    rgba.as_ptr(),
                    w as c_int,
                    h as c_int,
                    peak_nits,
                    white_nits,
                    rolloff,
                    image_gamma,
                    gm8.as_mut_ptr(),
                    minmax.as_mut_ptr(),
                ) == 0
            }
        }

        #[allow(dead_code)] // 旧无滚降入口（Kotlin JNI 兼容）；Rust 走 reconstruct_transform16_rolloff
        pub fn reconstruct_transform16(
            &self,
            rgba: &[u8],
            w: u32,
            h: u32,
            exposure: f64,
            gamma: f64,
            r_adj: f64,
            g_adj: f64,
            b_adj: f64,
            peak: f64,
            out: &mut [u8],
        ) -> bool {
            if out.len() != w as usize * h as usize * 6 {
                return false;
            }
            unsafe {
                (self.reconstruct_transform16)(
                    rgba.as_ptr(),
                    w as c_int,
                    h as c_int,
                    exposure,
                    gamma,
                    r_adj,
                    g_adj,
                    b_adj,
                    peak,
                    out.as_mut_ptr(),
                ) == 0
            }
        }

        /// 视频逐帧 B 曲线入口（明度 tone_gain + 白点滚降）。
        pub fn reconstruct_transform16_rolloff(
            &self,
            rgba: &[u8],
            w: u32,
            h: u32,
            exposure: f64,
            gamma: f64,
            r_adj: f64,
            g_adj: f64,
            b_adj: f64,
            peak: f64,
            rolloff: f64,
            out: &mut [u8],
        ) -> bool {
            let Some(f) = self.reconstruct_transform16_rolloff else {
                return false;
            };
            if out.len() != w as usize * h as usize * 6 {
                return false;
            }
            unsafe {
                f(
                    rgba.as_ptr(),
                    w as c_int,
                    h as c_int,
                    exposure,
                    gamma,
                    r_adj,
                    g_adj,
                    b_adj,
                    peak,
                    rolloff,
                    out.as_mut_ptr(),
                ) == 0
            }
        }

        /// 新旧 DLL 都可用（视频 GPU 入口要求 B 曲线 + 滚降，缺符号则整条视频 GPU 路径回退 CPU）。
        pub fn supports_video_rolloff(&self) -> bool {
            self.reconstruct_transform16_rolloff.is_some() && self.frame_submit_rolloff.is_some()
        }

        /// 视频 GPU 输入解读扩展是否可用（B 曲线 + 滚降 + EOTF/色域矩阵）。
        pub fn supports_video_rolloff_codec(&self) -> bool {
            self.reconstruct_transform16_rolloff_codec.is_some()
                && self.frame_submit_rolloff_codec.is_some()
        }

        /// 同步视频逐帧（带输入解读）：`transfer` 见 `InputCodec::transfer_code`，
        /// `matrix9=None` 表示单位阵（BT.709 主色）。
        #[allow(clippy::too_many_arguments)]
        pub fn reconstruct_transform16_rolloff_codec(
            &self,
            rgba: &[u8],
            w: u32,
            h: u32,
            exposure: f64,
            gamma: f64,
            r_adj: f64,
            g_adj: f64,
            b_adj: f64,
            peak: f64,
            rolloff: f64,
            transfer: c_int,
            matrix9: Option<&[f64; 9]>,
            out: &mut [u8],
        ) -> bool {
            let Some(f) = self.reconstruct_transform16_rolloff_codec else {
                return false;
            };
            if out.len() != w as usize * h as usize * 6 {
                return false;
            }
            let mp = match matrix9 {
                Some(m) => m.as_ptr(),
                None => std::ptr::null(),
            };
            unsafe {
                f(
                    rgba.as_ptr(),
                    w as c_int,
                    h as c_int,
                    exposure,
                    gamma,
                    r_adj,
                    g_adj,
                    b_adj,
                    peak,
                    rolloff,
                    transfer,
                    mp,
                    out.as_mut_ptr(),
                ) == 0
            }
        }

        // ---- 异步帧管线（视频逐帧） ----

        pub fn frame_prepare(&self, slot: c_int, w: c_int, h: c_int) -> bool {
            unsafe { (self.frame_prepare)(slot, w, h) == 0 }
        }

        /// 异步帧管线：单层色调映射 + B 曲线滚降
        /// （transform16_rolloff，params=[曝光=peak, 伽马, RGB 通道, peak, rolloff]）。
        pub fn frame_submit_rolloff(&self, slot: c_int, rgba: &[u8], params: &[f64]) -> bool {
            let Some(f) = self.frame_submit_rolloff else {
                return false;
            };
            unsafe {
                f(
                    slot,
                    rgba.as_ptr(),
                    1,
                    params.as_ptr(),
                    params.len() as c_int,
                ) == 0
            }
        }

        /// 异步帧管线：B 曲线 + 滚降 + 输入解读（`transfer` + 可空 3×3 矩阵）。
        pub fn frame_submit_rolloff_codec(
            &self,
            slot: c_int,
            rgba: &[u8],
            params: &[f64],
            transfer: c_int,
            matrix9: Option<&[f64; 9]>,
        ) -> bool {
            let Some(f) = self.frame_submit_rolloff_codec else {
                return false;
            };
            let mp = match matrix9 {
                Some(m) => m.as_ptr(),
                None => std::ptr::null(),
            };
            unsafe {
                f(
                    slot,
                    rgba.as_ptr(),
                    1,
                    params.as_ptr(),
                    params.len() as c_int,
                    transfer,
                    mp,
                ) == 0
            }
        }

        pub fn frame_wait(&self, slot: c_int, out: &mut [u8]) -> bool {
            unsafe { (self.frame_wait)(slot, out.as_mut_ptr()) == 0 }
        }

        pub fn frame_release(&self, slot: c_int) {
            unsafe { (self.frame_release_fn)(slot) }
        }
    }

    impl Drop for Gpu {
        fn drop(&mut self) {
            unsafe {
                (self.cleanup)();
            }
        }
    }
}

/// 帧管线（feature "gpu"）：pinned 双缓冲 + 每槽 stream 的异步泵。
///
/// 共享于视频 worker：worker 只调用 `submit`（满 4 槽时逐出最老的等待完成，
/// 经 channel 回传）；主线程在所有 worker 结束后调 `flush` + `close_tx` 收尾。
/// 并发安全：外部用 `Mutex<FramePump>` 保护。
#[cfg(feature = "gpu")]
pub struct FramePump {
    g: &'static bindings::Gpu,
    tx: Option<std::sync::mpsc::SyncSender<(usize, Vec<u8>)>>,
    pend: std::collections::VecDeque<(usize, usize)>, // (frame_idx, slot)
    slot_dims: [(u32, u32); MAX_FRAME_SLOTS],
    /// 等待/提交失败的帧（frame_idx, 原因）——由 `take_failed` 取走，调用方决定中止或回退。
    failed: Vec<(usize, String)>,
    next_slot: usize,
    slots: usize,
}

#[cfg(feature = "gpu")]
const MAX_FRAME_SLOTS: usize = 8;

#[cfg(feature = "gpu")]
impl FramePump {
    /// 槽数 = `HDRCONV_GPU_SLOTS`（1..=MAX_FRAME_SLOTS，默认 2）。
    /// 实测曲线（60 帧 4K，2026-08）：1 槽 7.6s/726MB、2 槽 7.5s/1225MB、
    /// 4 槽 7.2s/1394MB、8 槽 7.3s/1700MB → 2~4 槽封顶（SM/PCIe 饱和），
    /// 默认 2 兼顾速度与内存（双缓冲），可显式调大。
    pub fn try_new(tx: std::sync::mpsc::SyncSender<(usize, Vec<u8>)>) -> Option<Self> {
        let g = gpu()?;
        // 视频帧走 B 曲线 + 滚降 + 输入解读（codec）；旧 DLL 缺新符号 → 整条视频 GPU 路径回退 CPU
        if !g.supports_video_rolloff_codec() {
            return None;
        }
        let slots = std::env::var("HDRCONV_GPU_SLOTS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(2)
            .clamp(1, MAX_FRAME_SLOTS);
        Some(FramePump {
            g,
            tx: Some(tx),
            pend: std::collections::VecDeque::new(),
            slot_dims: [(0, 0); MAX_FRAME_SLOTS],
            failed: Vec::new(),
            next_slot: 0,
            slots,
        })
    }

    fn ensure_slot(&mut self, slot: usize, w: u32, h: u32) {
        if self.slot_dims[slot] != (w, h) {
            let _ = self.g.frame_prepare(slot as c_int, w as c_int, h as c_int);
            self.slot_dims[slot] = (w, h);
        }
    }

    /// 等待某槽完成 → 含 P7 头的完整 PAM（编码器 pam_pipe 可读）。失败记入 `failed` 并返回 None。
    fn emit(&mut self, frame_idx: usize, slot: usize) -> Option<(usize, Vec<u8>)> {
        let (w, h) = self.slot_dims[slot];
        let mut px = vec![0u8; w as usize * h as usize * 6];
        if self.g.frame_wait(slot as c_int, &mut px) {
            // 与 CPU 路径一致：P7 头 + 16-bit 大端像素（← ultra_hdr::pam_with_pixels）
            Some((frame_idx, crate::ultra_hdr::pam_with_pixels(w, h, &px)))
        } else {
            let msg = format!(
                "[gpu] frame_wait 失败（槽 {slot}，帧 {frame_idx}）：{}",
                self.g.error_message()
            );
            eprintln!("{msg}");
            self.failed.push((frame_idx, msg));
            None
        }
    }

    /// 提交一帧（异步）。满槽时逐出最老帧（等待完成），以 `Vec` 返回；
    /// 调用方应在**锁外**把这些帧经 channel 发给主线程（避免持锁阻塞）。
    ///
    /// `params`：transform16_rolloff 参数 `[曝光=peak, 伽马, R, G, B, peak, rolloff]`。
    pub fn submit(
        &mut self,
        frame_idx: usize,
        rgba: &[u8],
        w: u32,
        h: u32,
        params: &[f64],
    ) -> anyhow::Result<Vec<(usize, Vec<u8>)>> {
        self.submit_codec(frame_idx, rgba, w, h, params, 0, None)
    }

    /// 提交一帧（异步，带输入解读）：`params` = `[曝光=peak, 伽马, R, G, B, peak, rolloff]`；
    /// `transfer`/`matrix9` 见 `InputCodec::transfer_code` / `matrix`（None = 单位阵）。
    ///
    /// 单帧提交/等待失败不会中断整个泵：帧号与原因记入 `failed`（`take_failed` 读取），
    /// 已完成的在途帧仍经返回值交还调用方。
    #[allow(clippy::too_many_arguments)]
    pub fn submit_codec(
        &mut self,
        frame_idx: usize,
        rgba: &[u8],
        w: u32,
        h: u32,
        params: &[f64],
        transfer: c_int,
        matrix9: Option<&[f64; 9]>,
    ) -> anyhow::Result<Vec<(usize, Vec<u8>)>> {
        let mut done = Vec::new();
        while self.pend.len() >= self.slots {
            if let Some((f, s)) = self.pend.pop_front() {
                if let Some(d) = self.emit(f, s) {
                    done.push(d);
                }
            }
        }
        let slot = self.next_slot % self.slots;
        self.next_slot += 1;
        self.ensure_slot(slot, w, h);

        if !self
            .g
            .frame_submit_rolloff_codec(slot as c_int, rgba, params, transfer, matrix9)
        {
            let msg = format!(
                "[gpu] frame_submit_rolloff_codec 失败（槽 {slot}，帧 {frame_idx}）：{}",
                self.g.error_message()
            );
            eprintln!("{msg}");
            self.failed.push((frame_idx, msg));
        } else {
            self.pend.push_back((frame_idx, slot));
        }
        Ok(done)
    }

    /// 取走自上次调用以来失败的帧（frame_idx, 原因）。
    pub fn take_failed(&mut self) -> Vec<(usize, String)> {
        std::mem::take(&mut self.failed)
    }

    /// 等待并返回所有在途帧（应在所有 worker 结束后调用，主线程锁外发送）。
    pub fn flush(&mut self) -> Vec<(usize, Vec<u8>)> {
        let mut out = Vec::new();
        while let Some((f, s)) = self.pend.pop_front() {
            if let Some(d) = self.emit(f, s) {
                out.push(d);
            }
        }
        out
    }

    /// 释放 channel 发送端（主线程收尾时调用，令接收循环得以结束）。
    pub fn close_tx(&mut self) {
        self.tx = None;
    }

    /// 在途帧数（供收尾判断）。
    pub fn pending(&self) -> usize {
        self.pend.len()
    }
}

/// GPU 是否可用（默认构建 false；feature 下 DLL 加载成功才 true）。
#[cfg(feature = "gpu")]
pub fn gpu_available() -> bool {
    gpu().is_some()
}
#[cfg(not(feature = "gpu"))]
pub fn gpu_available() -> bool {
    false
}

/// 是否显式启用 GPU 路径（`HDRCONV_GPU=1`；避免破坏默认 CPU 对齐）。
#[cfg(feature = "gpu")]
pub fn gpu_enabled() -> bool {
    std::env::var("HDRCONV_GPU")
        .map(|v| v == "1")
        .unwrap_or(false)
}
#[cfg(not(feature = "gpu"))]
pub fn gpu_enabled() -> bool {
    false
}

#[cfg(feature = "gpu")]
fn gpu() -> Option<&'static bindings::Gpu> {
    static GPU: OnceLock<Option<bindings::Gpu>> = OnceLock::new();
    GPU.get_or_init(|| {
        for candidate in [
            "backend/cuda/hdr_gpu_ffi.dll",
            "../backend/cuda/hdr_gpu_ffi.dll",
            "../../backend/cuda/hdr_gpu_ffi.dll",
            "../../../backend/cuda/hdr_gpu_ffi.dll",
        ] {
            if let Some(g) = bindings::Gpu::try_load(candidate) {
                return Some(g);
            }
        }
        None
    })
    .as_ref()
}

// ============================================================
//  管线接入点（默认 CPU；HDRCONV_GPU=1 + feature 时走 GPU，失败回退 CPU）
//  非 feature 构建为编译期 stub（返回 None），调用方无需条件编译。
// ============================================================

/// PNG / jpg_icc 像素链路：明度 B 曲线 + 输出色域 + Oklab 色域拓展（GPU 版）。
///
/// 与 CPU `convert::apply_hdr_rec2020_pq` 同式（单一事实来源在 Rust）：
/// 峰值锚定 `m = 曝光 / y_max` → `tone_gain(y, m, rolloff, image_gamma).min(m)` →
/// 可选色域拓展（查表由 `convert::gamut_expand_f32` 预计算）→ 输出色域矩阵 → PQ。
///
/// **输入解读固定 sRGB / BT.709**：非默认解读（PQ/HLG/其它输入色域）返回 `None`，
/// 由 CPU 走 `InputCodec` 重建。旧 DLL 缺 `_v2` 符号时同样回退 CPU。
#[cfg(feature = "gpu")]
pub fn try_gpu_rec2020_pq(img: &ImageData, settings: &Settings) -> Option<Vec<u8>> {
    if !gpu_enabled() {
        return None;
    }
    if !crate::colorspace::InputCodec::from_settings(settings).is_default() {
        return None;
    }
    let g = gpu()?;
    if !g.supports_rec2020_pq_v2() {
        return None;
    }
    let out_gamut = settings.output_gamut.as_deref().unwrap_or("2020");
    let gamut_code: c_int = match out_gamut.to_ascii_lowercase().as_str() {
        "p3" | "display-p3" | "displayp3" => 1,
        "srgb" | "709" => 0,
        _ => 2,
    };
    let strength = settings.gamut_expand.clamp(0.0, 1.0);
    let table = if strength > 0.0 && gamut_code != 0 {
        crate::convert::gamut_expand_f32(out_gamut)
            .map(|(t, nl, nh)| (t, nl as c_int, nh as c_int))
    } else {
        None
    };
    let mut out = vec![0u8; img.pixels.len()];
    // 图片页「全局亮度（尼特）」：只把 G 反解成旧 rolloff 参数传给原 `_v2` 内核，
    // 内核不变（m 仍按 y_max 峰值锚定，全局/局部色调算法照旧）。
    let mut curve_rolloff = settings.rolloff;
    if let Some(global_nits) = settings.global_brightness() {
        curve_rolloff = crate::ultra_hdr::global_brightness_rolloff(
            global_nits,
            settings.white_nits,
            settings.peak_nits,
        );
    }
    let ok = g.apply_hdr_rec2020_pq_v2(
        &img.pixels,
        img.width,
        img.height,
        settings.peak_nits,
        settings.white_nits,
        curve_rolloff,
        settings.image_gamma,
        gamut_code,
        strength,
        table.as_ref().map(|(t, nl, nh)| (t.as_slice(), *nl, *nh)),
        &mut out,
    );
    if ok {
        Some(out)
    } else {
        eprintln!(
            "[gpu] apply_hdr_rec2020_pq_v2 失败：{}，回退 CPU",
            g.error_message()
        );
        None
    }
}
#[cfg(not(feature = "gpu"))]
pub fn try_gpu_rec2020_pq(_img: &ImageData, _settings: &Settings) -> Option<Vec<u8>> {
    None
}

/// Ultra HDR：主图 sRGB→Display-P3（GPU 版）。
#[cfg(feature = "gpu")]
pub fn try_gpu_srgb_to_p3(rgba: &[u8], w: u32, h: u32) -> Option<Vec<u8>> {
    if !gpu_enabled() {
        return None;
    }
    let g = gpu()?;
    let mut out = vec![0u8; rgba.len()];
    if g.srgb_to_p3(rgba, w, h, &mut out) {
        Some(out)
    } else {
        eprintln!("[gpu] srgb_to_p3 失败：{}，回退 CPU", g.error_message());
        None
    }
}
#[cfg(not(feature = "gpu"))]
pub fn try_gpu_srgb_to_p3(_rgba: &[u8], _w: u32, _h: u32) -> Option<Vec<u8>> {
    None
}

/// Ultra HDR：增益图（GPU 版，B 曲线 + 局部镜面高光）。
///
/// 与 CPU `ultra_hdr::compute_gain_map` 同式：先在 Rust 端按 `settings.gain_scale`
/// box-average 下采样，再交给 CUDA 算亮度/峰值锚定/top-hat 镜面高光/量化。
/// 返回 **(低分辨率增益图, 元数据)**，元数据与 CPU 完全一致（避免两处各写一份）。
///
/// **输入解读固定 sRGB / BT.709**（增益图亮度按其原始编码线性化），非默认解读回退 CPU。
#[cfg(feature = "gpu")]
pub fn try_gpu_compute_gainmap(
    rgba: &[u8],
    w: u32,
    h: u32,
    settings: &Settings,
) -> Option<(Vec<u8>, crate::ultra_hdr::GainMapMetadata)> {
    if !gpu_enabled() {
        return None;
    }
    if !crate::colorspace::InputCodec::from_settings(settings).is_default() {
        return None;
    }
    let g = gpu()?;
    if !g.supports_gainmap_bcurve() {
        return None;
    }
    let gain_scale = settings.gain_scale.max(1);
    let gm_w = (w / gain_scale).max(1);
    let gm_h = (h / gain_scale).max(1);
    // 与 CPU 链路一致：先 box-average 下采样主图到增益图分辨率
    let low_rgba = crate::ultra_hdr::downscale_area_average_box_rgba(
        rgba,
        w as usize,
        h as usize,
        gm_w as usize,
        gm_h as usize,
    );
    // 图片页「全局亮度（尼特）」：只把 G 反解成旧 rolloff 参数传给原 `_bcurve` 内核，
    // 内核不变（m_eff 仍按 y_max 峰值锚定，top-hat 局部高光照旧）。
    let mut curve_rolloff = settings.rolloff;
    if let Some(global_nits) = settings.global_brightness() {
        curve_rolloff = crate::ultra_hdr::global_brightness_rolloff(
            global_nits,
            settings.white_nits,
            settings.peak_nits,
        );
    }
    let mut gm8 = vec![0u8; gm_w as usize * gm_h as usize];
    let mut minmax = [0.0f64; 2];
    if g.compute_gainmap_bcurve(
        &low_rgba,
        gm_w,
        gm_h,
        settings.peak_nits,
        settings.white_nits,
        curve_rolloff,
        settings.image_gamma,
        &mut gm8,
        &mut minmax,
    ) {
        let exposure = (settings.peak_nits / settings.white_nits).max(1.0);
        Some((
            gm8,
            crate::ultra_hdr::GainMapMetadata {
                min_content_boost: minmax[0],
                max_content_boost: minmax[1],
                gamma: 1.0,
                offset_sdr: 1.0 / 64.0,
                offset_hdr: 1.0 / 64.0,
                hdr_capacity_min: 1.0,
                // 与 CPU 相同：显示 headroom = 峰值/白点（不是最大增益）
                hdr_capacity_max: exposure,
            },
        ))
    } else {
        eprintln!(
            "[gpu] compute_gainmap_bcurve 失败：{}，回退 CPU",
            g.error_message()
        );
        None
    }
}
#[cfg(not(feature = "gpu"))]
pub fn try_gpu_compute_gainmap(
    _rgba: &[u8],
    _w: u32,
    _h: u32,
    _settings: &Settings,
) -> Option<(Vec<u8>, crate::ultra_hdr::GainMapMetadata)> {
    None
}

/// 视频逐帧：亮度 B 曲线 + 白点滚降重建 → n*6 大端 16-bit 像素（GPU 版）。
#[cfg(feature = "gpu")]
pub fn try_gpu_reconstruct_transform16_pixels(
    rgba: &[u8],
    w: u32,
    h: u32,
    exposure: f64,
    gamma: f64,
    r_adj: f64,
    g_adj: f64,
    b_adj: f64,
    peak: f64,
    rolloff: f64,
) -> Option<Vec<u8>> {
    if !gpu_enabled() {
        return None;
    }
    let g = gpu()?;
    // 旧 DLL 缺 `_rolloff` 符号 → 回退 CPU（不能悄悄按旧曲线算，否则与导出设置不一致）
    if !g.supports_video_rolloff() {
        return None;
    }
    let mut out = vec![0u8; w as usize * h as usize * 6];
    if g.reconstruct_transform16_rolloff(
        rgba, w, h, exposure, gamma, r_adj, g_adj, b_adj, peak, rolloff, &mut out,
    ) {
        Some(out)
    } else {
        eprintln!(
            "[gpu] reconstruct_transform16_rolloff 失败：{}，回退 CPU",
            g.error_message()
        );
        None
    }
}
#[cfg(not(feature = "gpu"))]
pub fn try_gpu_reconstruct_transform16_pixels(
    _rgba: &[u8],
    _w: u32,
    _h: u32,
    _exposure: f64,
    _gamma: f64,
    _r_adj: f64,
    _g_adj: f64,
    _b_adj: f64,
    _peak: f64,
    _rolloff: f64,
) -> Option<Vec<u8>> {
    None
}

/// 视频逐帧（带输入解读）：按 `Settings` 的输入传递函数/色域（HLG/PQ/g22/g28/lin/sRGB 与 11 色域）
/// 在 GPU 上完成 EOTF → 色域→709 → 明度 B 曲线 + 白点滚降 → 伽马 → 16-bit 大端像素。
///
/// 与 CPU `ultra_hdr::reconstruct_linear_hdr_transform` 同式（`InputCodec::from_settings`）。
/// 旧 DLL 缺 `hdr_ffi_reconstruct_transform16_rolloff_codec` 符号时返回 None → 调用方回退 CPU。
#[cfg(feature = "gpu")]
pub fn try_gpu_reconstruct_transform16_pixels_codec(
    rgba: &[u8],
    w: u32,
    h: u32,
    settings: &Settings,
    peak: f64,
) -> Option<Vec<u8>> {
    if !gpu_enabled() {
        return None;
    }
    let g = gpu()?;
    if !g.supports_video_rolloff_codec() {
        return None;
    }
    let codec = crate::colorspace::InputCodec::from_settings(settings);
    let matrix = codec.matrix();
    let exposure = peak.max(1e-6);
    let norm_peak = peak.max(1e-6);
    let rolloff = settings.rolloff.clamp(0.0, 1.0);
    let mut out = vec![0u8; w as usize * h as usize * 6];
    if g.reconstruct_transform16_rolloff_codec(
        rgba,
        w,
        h,
        exposure,
        settings.gamma,
        settings.rgb.red,
        settings.rgb.green,
        settings.rgb.blue,
        norm_peak,
        rolloff,
        codec.transfer_code(),
        matrix.as_ref(),
        &mut out,
    ) {
        Some(out)
    } else {
        eprintln!(
            "[gpu] reconstruct_transform16_rolloff_codec 失败：{}，回退 CPU",
            g.error_message()
        );
        None
    }
}
#[cfg(not(feature = "gpu"))]
pub fn try_gpu_reconstruct_transform16_pixels_codec(
    _rgba: &[u8],
    _w: u32,
    _h: u32,
    _settings: &Settings,
    _peak: f64,
) -> Option<Vec<u8>> {
    None
}

// ============================================================
//  非 feature 构建的 FramePump stub（调用方无需条件编译）
// ============================================================

#[cfg(not(feature = "gpu"))]
pub struct FramePump;

#[cfg(not(feature = "gpu"))]
impl FramePump {
    pub fn try_new(_tx: std::sync::mpsc::SyncSender<(usize, Vec<u8>)>) -> Option<Self> {
        None
    }
    pub fn submit(
        &mut self,
        _frame_idx: usize,
        _rgba: &[u8],
        _w: u32,
        _h: u32,
        _params: &[f64],
    ) -> anyhow::Result<Vec<(usize, Vec<u8>)>> {
        Err(anyhow::anyhow!("GPU 帧管线不可用（未启用 feature gpu）"))
    }
    #[allow(clippy::too_many_arguments)]
    pub fn submit_codec(
        &mut self,
        _frame_idx: usize,
        _rgba: &[u8],
        _w: u32,
        _h: u32,
        _params: &[f64],
        _transfer: i32,
        _matrix9: Option<&[f64; 9]>,
    ) -> anyhow::Result<Vec<(usize, Vec<u8>)>> {
        Err(anyhow::anyhow!("GPU 帧管线不可用（未启用 feature gpu）"))
    }
    pub fn take_failed(&mut self) -> Vec<(usize, String)> {
        Vec::new()
    }
    pub fn flush(&mut self) -> Vec<(usize, Vec<u8>)> {
        Vec::new()
    }
    pub fn close_tx(&mut self) {}
    pub fn pending(&self) -> usize {
        0
    }
}
