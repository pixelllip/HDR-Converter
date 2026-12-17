# HDR Converter（Electron）

SDR 图片 / 视频 → HDR 的 Windows 桌面转换工具。

- **图片**：HDR PNG（Rec.2020/PQ + ICC）、HDR JPEG（ICC 增益）、**Ultra HDR JPEG**（增益图双 JPEG，Android/Chrome 可解析）
- **视频**：SDR → **HDR10 / HLG MP4**（HEVC / AV1，10-bit；输入解读始终跟随源元数据、SDR/未标默认 HLG；「传递函数」下拉只选输出编码曲线，色域跟随「内容信号」），并可选附加 **Eclipsa（ST 2094-50 动态元数据，基带传函锁定 PQ/HLG 两选一，色域可选 P3/BT.2020）**
- 后端为 **Rust（hdrconv，唯一引擎）**；Kotlin JVM 后端已停止维护并归档（`archive/kotlin-backend/`）
- 全程可选 **CUDA GPU 加速**（图片 ICC 链路与增益图、视频逐帧 16-bit 重建（CLI 与 Electron `/video-frame` 均已接入 CUDA 帧泵）/ NVDEC 解码 / NVENC 编码），不可用时自动回退 CPU

Copyright © 2026 pixelllip — Apache License 2.0。部分第三方组件声明见仓库 `main` 分支的 `LICENSE` / `NOTICE` 文件。

---

## 架构总览

```
┌────────────────────────────────────────────────────────────┐
│ Electron 渲染进程（views/home·image·video.html + md3.css/js）│
│                contextBridge（preload.js）↔ IPC             │
└──────────────────────────┬─────────────────────────────────┘
                           │
┌──────────────────────────▼─────────────────────────────────┐
│ 主进程 main.js                                             │
│  · 窗口 / 对话框 / 拖拽 / 进度转发                          │
│  · 后端引擎管理：Rust hdrconv serve（唯一引擎；Kotlin 已归档）   │
│  · CUDA 检测（nvidia-smi）                                  │
│  · video_converter.js（ffmpeg 视频管道）+ mp4_hdr.js（盒注入） │
│    + st2094_50_inject.js（Eclipsa 注入）                    │
│  · Eclipsa：spawn hdrconv.exe attach-eclipsa / analyze-eclipsa │
│    / read-hdr-meta（后处理 / 动态预览预分析 / 元数据读取）     │
└───────────────┬──────────────────────────────┬─────────────┘
                │ HTTP JSON                     │ spawn
┌───────────────▼──────────────┐   ┌───────────▼─────────────┐
│ Rust  hdrconv serve（axum）   │   │ hdrconv.exe CLI         │
│  /convert /preview            │   │  · 图片批量 / 视频转换    │
│  /video-frame /batch/convert  │   │  · attach-eclipsa        │
│  /batch/progress /batch/cancel│   │  · analyze-eclipsa       │
│  /cancel /progress /status    │   │  · read-hdr-meta         │
│  /health                      │   └─────────────────────────┘
└───────────────┬──────────────┘
                │
     backend/ffmpeg（ffmpeg 9.0：libx265 / hevc_nvenc / zscale / cuvid）
     backend/cuda（CUDA 内核：hdr_gpu_ffi.dll C ABI（Rust 用）；hdr_gpu_jni.dll JNI 仅供存档 Kotlin 复现）
```

Rust 引擎通过 stdout 打印端口行 `HDR_BACKEND_PORT:<port>`，主进程轮询 `/health` 就绪后即用。Kotlin 后端已停止维护（归档于 `archive/kotlin-backend/`），不再作为回退引擎。

---

## 转换链路

### 图片

| 输出格式 | 像素处理 | 封装 |
|---|---|---|
| **HDR PNG** | sRGB→线性→明度 B 曲线（中调抬升 + 白点按「全局亮度」换算的滚降系数滚降）→输出色域（2020/P3/sRGB）→PQ 编码 | PNG + iCCP（跟随输出色域的 ICC） |
| **HDR JPEG（jpg_icc）** | 同上（输出色域可选） | JPEG + APP2 `ICC_PROFILE` |
| **Ultra HDR JPEG（jpg）** | 主图=原始输入像素（原汤化原食：按检测到的输入色彩空间标对应 ICC，不默认转 P3），增益图=同一 B 曲线（中调抬升 + 白点滚降）+ 局部镜面高光推到峰值 | 双 JPEG + XMP（GContainer/hdrgm）+ MPF 多图索引 + ICC |

单张 / 批量（并发 = 核心数/2+1）/ 实时预览均可用；峰值亮度、参考白、**亮度模式（「亮度滚降」0~1 比例 /「直接全局亮度」尼特，二者共存可切换；ICC 与 Ultra HDR 共用）**、伽马、ICC 输出色域（BT.2020 / Display P3 / sRGB）由界面设置；EXIF Orientation 自动转正。实际全局亮度 `G = 参考白 + (峰值 − 参考白) × rolloff`：滚降模式按比例生效并实时显示实际 G（尼特，只读）；直接全局亮度模式直接填 G（参考白~峰值，越界钳制），切换模式时按当前实际 G 连续换算。后端最终都换算回原 `rolloff` 后交给原有 B 曲线（`y_max` 峰值锚定、局部镜面高光算法均不改）。视频侧同样提供这两种亮度模式（见下）。

### 视频

逐帧重建（单一模式：单层色调映射——线性化 → 明度 B 曲线（**亮度域伽马 `imageGamma`：先 `y^γ`，只改亮度不改色度**；中调抬升 + 白点按 **有效滚降系数 r_eff** 滚降）→ 逐通道伽马（固定 gamma=1.0）→ Rec.2020/PQ 或 HLG；视频页与图片页同构提供「亮度滚降」/「直接全局亮度」双模式：滚降模式显示实际基带全局亮度 `G = 参考白 + (峰值 − 参考白) × rolloff`（尼特，随峰值/参考白更新），直接模式填 `G∈[参考白, 峰值]` 并由 `r_eff = (G − 参考白)/(峰值 − 参考白)` 归一；`r_eff` 与 `imageGamma` 分发给 `/video-frame` 基带重建、`analyze-eclipsa` 预分析（`--rolloff` / `--image-gamma`）、`HdrPreviewMedia` 实时预览（`rolloff`/`imageGamma`）与 AGTM 缓存键；B 曲线本身与局部高光/元数据算法均不改，默认 `imageGamma=1.0` 时视频输出与原行为逐值一致；视频产物以 HDR10 元数据（mdcv/clli）承载，不内嵌 ICC；「转换方式」参数与旧逐帧增益图（Ultra HDR 式）链路均已移除，2026）：

```
解码（NVDEC CUDA 优先 → CPU 回退）→ PNG 帧
→ 后端 /video-frame（8 并发，帧内单线程）mode=transform 单层色调映射
→ 16-bit PAM → ffmpeg 编码器 stdin（pam_pipe，延迟启动，不落盘）
→ 编码器（x265 默认 / nvenc / av1 / av1_nvenc，不可用自动降级）
→ NVENC 编码高度归一 → 合并原音频 → 注入 mdcv/clli 容器盒 → HDR10/HLG MP4
```

**Eclipsa（ST 2094-50 动态元数据，可选）**：在完成的 HDR10 MP4 上做文件级后处理——`signalstats` 逐帧 YMAX → 按基带传函换算亮度（PQ → PQ EOTF；HLG → HLG EOTF+OOTF，按 1000 nit 参考显示器口径）→ 场景切分窗（scene/uniform，镜头切阈值/最小窗时长可调）→ 每窗 MaxCLL/Hbaseline → 参考白配方载荷 → 注入 T.35 动态元数据（HEVC Annex B 按 AUD 插 Prefix_SEI；AV1 帧尾插 metadata OBU）→ remux 回 MP4。由主进程 spawn `hdrconv.exe attach-eclipsa` 执行（独立后处理，与编码引擎无关）；**前端锁定「传递函数」为 PQ / HLG 两选一（= Eclipsa 基带传函，分析端按所选基带换算亮度，其余传函回退 PQ），色域可选 P3 / BT.2020（其余回退 BT.2020）**——元数据增益应用空间随输出色域声明（P3 走通用分支 chromaticities_mode=1，BT.2020 走紧凑 C.3.8 配方），支持 HEVC/AV1，失败自动回退 HDR10。导出前可先用 `analyze-eclipsa` 对素材做逐窗预分析（为预览端动态 2094-50 渲染预生成窗口表）。视频页的「全局亮度」是**基带白端（逐窗动态映射前）**，`HdrReferenceWhite` 仍单独取参考白（默认 203，不改成 G）；最终屏幕亮度还受各显示器 `H_target` 与目标白亮度影响。

---

## GPU 加速层次

| 环节 | 实现 |
|---|---|
| 图片 Rec.2020/PQ 变换（B 曲线 + 输出色域 + Oklab 色域拓展）、增益图（B 曲线 + 局部镜面高光） | Rust FFI（`_v2` / `_bcurve` 内核；色域拓展查表由 Rust 预计算后上传）；4K 实测 ICC 471→33ms（14.4×）、增益图 1099→202ms（5.4×） |
| 视频帧重建（16-bit PAM 单层色调映射 + 亮度滚降） | Rust FFI 异步帧管线（`FramePump`：pinned 双缓冲 + 多槽 stream，`HDRCONV_GPU_SLOTS` 可调；`hdr_ffi_*_rolloff_codec` 支持 HLG/PQ/g22/g28/lin/sRGB 输入传递函数与输入色域→709 矩阵）；`hdrconv video` CLI 与 Electron `/video-frame` 共用 GPU 帧泵，`/status` 如实上报 `method=cuda` |
| 视频解码 | ffmpeg NVDEC（`-hwaccel cuda`，失败回退软解） |
| 视频编码 | NVENC（`hevc_nvenc` / `av1_nvenc`） |

Rust GPU 需 `cargo build --features gpu` 且 `HDRCONV_GPU=1`（Electron 主进程启动后端时默认注入 `=1`，设 `HDRCONV_GPU=0` 可强制纯 CPU）；内核为 float32/double 混合，与 CPU float64 逐位对齐契约在图片 8-bit 上略有 ±1 差异，视频 codec 内核实测 16-bit 最大差 1 LSB。

---

## 目录结构

```
main.js                 主进程（窗口/IPC/引擎管理/Eclipsa 后处理）
preload.js              contextBridge API
video_converter.js      ffmpeg 视频管道（解码/逐帧重建/编码/合音频）
mp4_hdr.js              MP4 mdcv/clli 容器盒注入
st2094_50.js            ST 2094-50（Application #5）载荷编码 / SEI 组装
st2094_50_inject.js     Eclipsa 元数据附加（JS 链路：分析/分窗/注入/remux）
hevc_inject.js          HEVC Annex B 按 AUD 注入 Prefix_SEI（st2094_50_inject 依赖）
views/                  home·image·video 三页 UI + md3.css/js + hdr_preview_media.js（实时预览）
hdr_preview/            独立单文件 HDR 预览演示页（hdr-explorer 风格，预览链路原型）
assets/                 图标 + ICC（2020_profile.icc / display_p3_*.icc）
backend/
  rust/                 Rust 后端（axum HTTP + CLI，唯一引擎）
    src/server.rs       axum HTTP 端点（/convert /preview /video-frame /batch/* …）
    src/video.rs        视频 → HDR10 全流程（解码/逐帧重建/编码/合流/mdcv+clli）
    src/ultra_hdr.rs    Ultra HDR 增益图编码 / 明度 B 曲线 / 逐帧单层色调映射
    src/st2094_50.rs    ST 2094-50（Application #5）载荷编码
    src/eclipsa.rs      逐窗动态元数据注入（signalstats/AnnexB/SEI/OBU/remux）
    src/gpu.rs          CUDA C-ABI FFI + 异步帧管线（FramePump）
  cuda/                 CUDA 内核 + FFI DLL 构建脚本（jni/build_ffi.bat → hdr_gpu_ffi.dll）
  ffmpeg/               ffmpeg 9.0（libx265/hevc_nvenc/zscale/cuvid）
archive/
  kotlin-backend/       已停止维护的 Kotlin JVM 后端存档（代码/构建脚本/jar，仅供复现旧产物）
docs/                   可行性/集成决策文档（Android·Flutter、HDR 预览集成计划）
tests/                  后端/链路回归与验证脚本
MEMORY.md               项目记忆（架构决策、踩坑、待办）
```

---

## 构建与运行

### 开发运行

```bash
npm install
npm start          # electron .，热重载 views/ 与 preload.js
```

> 首次启动会拉后端：Rust `hdrconv serve`（唯一引擎；Kotlin 已归档不再回退）。`dist/win-unpacked/` 为已打包解包目录，可直接运行。

### 打包

```bash
npm run dist       # electron-builder --win portable → dist/HDR-Converter-<ver>.exe
```

> 首次打包需下载 Electron 44.x 二进制（约 158 MB）与 NSIS / 7z 工具链。GitHub Releases 在国内常报 `connect ETIMEDOUT ...:443`，因此仓库根目录的 `.npmrc` 已把下载源指向 npmmirror 镜像（`electron_mirror` / `electron_builder_binaries_mirror`），npm 11 会顺带打印 `Unknown project config` 警告，可忽略。若某版 npm 不再转发这类配置，改用环境变量等价：
>
> ```powershell
> $env:ELECTRON_MIRROR = "https://npmmirror.com/mirrors/electron/"
> $env:ELECTRON_BUILDER_BINARIES_MIRROR = "https://npmmirror.com/mirrors/electron-builder-binaries/"
> npm run dist
> ```
>
> 下载结果缓存在 `%LOCALAPPDATA%\electron\Cache` 与 `%LOCALAPPDATA%\electron-builder\Cache`，之后重复打包不再联网。

打包内容（`package.json` build.files）：`main.js` / `preload.js` / `video_converter.js` / `mp4_hdr.js` / `st2094_50.js` / `st2094_50_inject.js` / `hevc_inject.js`、`views`、`assets`、`backend/ffmpeg`、`backend/cuda`、`backend/rust/target/release/hdrconv.exe`。JS 与视图留在 asar 内由 Electron 读取；`backend/ffmpeg`、`backend/cuda`（FFI DLL）与 `hdrconv.exe` 被外部进程（ffmpeg / libloading / CLI spawn）读取，必须 asarUnpack 解包。

### 后端

| 后端 | 构建 | 产物 |
|---|---|---|
| Rust（唯一引擎） | `cargo build --release`（GPU：`--features gpu`） | `backend/rust/target/release/hdrconv.exe` |
| Kotlin（已归档，仅复现旧产物） | `archive/kotlin-backend/build_backend.bat`（自动探测 JDK 17~21 + Gradle Wrapper） | `archive/kotlin-backend/build/libs/hdr-converter-backend.jar` |
| CUDA（Rust 用） | `backend/cuda/jni/build_ffi.bat`（C ABI；需 CUDA Toolkit + JDK jni.h + VS） | `backend/cuda/hdr_gpu_ffi.dll` |

> 说明：`backend/cuda/jni/build_jni.bat`（→ `hdr_gpu_jni.dll`，JNI 接口）仅供存档 Kotlin 后端复现用；现行 Rust 引擎只需 `build_ffi.bat` 产物。

### 可用环境变量

| 变量 | 作用 |
|---|---|
| `HDRCONV_GPU=1` | 启用 Rust GPU 路径（需 `--features gpu` + DLL 可加载） |
| `HDRCONV_GPU_SLOTS` | GPU 帧管线槽数（1..8，默认 2） |
| `HDR_JDK_HOME` / `HDR_GRADLE_HOME` | 仅存档 Kotlin 构建用（指定 JDK 17~21 / Gradle 缓存目录） |

---

## 测试

`tests/` 内为 Node 回归脚本（Rust 侧另有 `cargo test`，见 `backend/rust/tests/regression.rs`），覆盖：图片三格式一致性（`verify_ultrahdr.js` / `verify_image_rec2020.js` / `jpg_icc_test.js` / `roundtrip_test.js` / `check_structure.js`）、视频链路（`verify_video_convert.js` / `verify_video_direct_hdr.js` / `verify_video_rgb.js` / `verify_video_frame.js` / `verify_video_nvenc.js` / `verify_white_peak.js` / `verify_video_resolution.js` / `verify_video_preview_color.js` / `verify_video_firstframe_preview.js` / `verify_input_signal.js`）、批量与取消（`batch_test.js` / `verify_batch_cancel.js`）、GPU==CPU 对照（`gpu_cpu_consistency.js` / `verify_rec2020_gpu_cpu.js`）、EXIF 转正（`verify_exif_orientation_parser.js` / `verify_exif_orientation_preview.js`）、Rust 基线（`rust_baseline.js`）、前端内联 JS 语法（`check_inline_syntax.js` / `smoke_video_modules.js`）等。

## 相关文档

- `MEMORY.md` — 架构决策、历史踩坑、待办
- `docs/HDR_PREVIEW_INTEGRATION_PLAN_zh.md` — 导出端参数模型与 hdr_preview 媒体预览的集成计划
- `docs/ANDROID_FLUTTER_DECISION_zh.md` — Android / Flutter 移植可行性决策
- `docs/UPDATE_NOTES_vs_0.3.2.md` — 对比 0.3.2 发行版的更新说明
- `hdr_preview/` — HDR 预览台独立演示页（`README.md` 与双预览链路渲染文档 `RENDERING.md`）
- `experiments/eclipsa-st2094-50/` — ST 2094-50 / Eclipsa 可行性与 POC 研究
- `backend/cuda/BUILD.md` — CUDA 构建指南（注：含旧 Flutter 项目时期内容，以 `jni/build_*.bat` 为准）
