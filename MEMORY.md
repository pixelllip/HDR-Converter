# 项目记忆（MEMORY）

> 本文档记录本项目（HDR Converter Electron）的关键架构、已踩过的坑、以及历次优化的决策流程，供后续开发快速回顾，避免重复踩坑。

## 项目概览

- **用途**：图片（HDR PNG / Ultra HDR JPEG）与视频（SDR→HDR10）转换工具（Electron 桌面应用）
- **架构**：
  - 主进程 `main.js`（窗口、IPC、后端进程管理）
  - `video_converter.js`（视频转换：ffmpeg 封装 + 逐帧调用 Rust 后端）
  - 前端三页 `views/home.html`、`image.html`、`video.html` + `md3.css/js`
  - **Rust 后端 `backend/rust/`**（hdrconv：CLI + `serve` HTTP 服务，端口自动选择，`HDR_BACKEND_PORT:xxxx` 输出），**当前唯一引擎**，负责图片/视频逐帧的 HDR 重建计算
  - ~~Kotlin 后端 `backend/kotlin/`~~：**已停止维护，归档到 `archive/kotlin-backend/`**（2026，原代码/构建脚本/jar 均保留在存档，可复现旧产物；运行不再使用）
  - ffmpeg 9.0 essentials（`backend/ffmpeg/`，含 libx265 / hevc_nvenc / zscale / cuvid）
  - CUDA：`backend/cuda/`（图片链路 + 视频逐帧重建 GPU 加速；Electron `/video-frame` 与 CLI 均已接入 FramePump）
- **开发模式热重载**：保存 `views/` 下文件或 `preload.js` 自动刷新窗口；**改 `main.js`/`video_converter.js` 需重启应用**；改 Rust 需 `cargo build --release`（backend/rust）重建 hdrconv.exe 后重启（或直接用 serve 人肉验证）

## 构建后端（重要——Rust 唯一引擎）

- **Rust 引擎构建**：`cd backend/rust && cargo build --release` → `backend/rust/target/release/hdrconv.exe`（Electron 运行时与 CLI 均用此 exe）
- ~~Kotlin 构建脚本~~（`build_backend.bat` → `backend/build_backend.ps1`）已随 Kotlin 一起归档到 `archive/kotlin-backend/`，**仅用于复现旧产物**，正常运行不再需要
- 存档内记录的 PowerShell 5.1 坑（脚本必须 UTF-8 带 BOM、`ValueFromRemainingArguments` 必须是 param 块最后）与 `.gradle_fresh` 缓存说明，仅对复现 Kotlin 旧产物有意义

## 视频转换链路（单一模式）

- **逐帧单层色调映射（transform，与图片侧共用亮度 B 曲线）**：`/video-frame`（8 并发，帧内单线程）
  逐帧重建线性 HDR → 16-bit PAM → ffmpeg 编码。数学：线性化 → 明度 `y` →
  `tone_gain(y, m=峰值/白点, rolloff, image_gamma)`（亮度域伽马 `y^γ` + 中调抬升 + 白点滚降，2026-11 接入；**m 固定为曝光，
  不按帧内最亮点锚定**——逐帧锚定会随内容明暗呼吸/闪烁）→ RGB × 增益 → 逐通道伽马 →
  Rec.2020/PQ；视频产物以 HDR10 元数据（mdcv/clli）承载，**不内嵌 ICC**。
  `rolloff`（0~1，默认 0.45）沿用旧图片侧同参：1=白点到峰值，0=白点保持参考白。
  **注意（2026-11 后）图片页与视频页都提供两种模式共存：「亮度滚降」（rolloff 0~1）与「直接全局亮度」（尼特）；后者换算回等效 rolloff，核心曲线与 y_max 锚定不变。视频页统一归一到同一个有效 r_eff 再分发。**
- **2026 决策：「转换方式」参数已从前端移除**，固定 transform；随后彻底清理：旧 gainmap（逐帧增益图 / Ultra HDR 式）
  的 JS/Rust/CUDA/测试/文档代码全部删除（图片侧 Ultra HDR JPEG 增益图不受影响，仍保留）。

## 视频亮度滚降（2026-11）

- **背景**：图片侧早已改为明度 B 曲线（中调抬升 + 白点按 `rolloff` 滚降），视频侧仍是
  `(线性 × 曝光)^γ`（白点=峰值、无滚降）。本次把视频帧重建接到同一 `tone_gain` 上。
- **数学**（CPU `reconstruct_linear_hdr_transform` / `video_direct_preview_rgba`）：
  `线性RGB → y=lum(709系数) → gain=min(tone_gain(y, m=峰值/白点, rolloff, 1.0), m)`
  → `RGB×gain` → 逐通道 `γ`（`settings.gamma`，UI 固定 1.0）→ `clamp(·,0,peak)/peak`。
  `m` **固定为曝光、不做逐帧最亮点锚定**（`tone_exposure` 那种锚定会让整段视频随内容明暗
  呼吸/闪烁）。`rolloff=1` 白点到峰值（与旧行为白点一致，但中调仍按 B 曲线抬升）；
  `rolloff=0` 白点=参考白。归一化不变：PAM 1.0 = peakNits（zscale npl），故
  `nits = L × white_nits`（L 为 tone 输出、单位=参考白）。
- **参数链路**：`Settings.rolloff` 本来就是 ICC/Ultra HDR 共用字段，视频侧直接复用，无新增字段：
  UI（video.html「峰值亮度与参考白 → 白点滚降系数」）→ `settings.rolloff` →
  `video_converter.js` 每帧 POST `/video-frame` 的 `settings.rolloff` → server `to_settings()`
  的 `unwrap_or(0.45)`。CLI `hdrconv video --rolloff`（默认 0.45）→ `VideoOptions.rolloff`。
- **预览 WYSIWYG**（`views/hdr_preview_media.js`）：GL 着色器 ③.2 与 CPU 回退链同式——
  用 content_gain 反解出 SDR 白点归一线性值（先转 BT.709 再算明度，与导出 `InputCodec` 一致），
  套 `toneTarget` 后乘 `增益 / content_gain`；AGTM（ST 2094-50 预览）在其后应用，
  与「先写帧、再由播放器应用元数据」的导出顺序一致。`applyContent` 新增 `rolloff`/`toneEnabled`。
- **GPU**：CUDA 新增 `kFrameTransform16Rolloff` + 新符号
  `hdr_ffi_reconstruct_transform16_rolloff` / `hdr_ffi_frame_submit_rolloff`（**不改旧签名**，
  旧 DLL 缺符号 → 视频 GPU 入口回退 CPU，不会按旧曲线静默算错）。内核放在 `hdr_gpu_ffi.cu`
  （include `hdr_gpu_jni.cu` 之后），**JNI 源码/`hdr_gpu_jni.dll` 不动**（归档 Kotlin 侧保持原样）。
  `backend/cuda/hdr_gpu_ffi.dll` 已重编译（nvcc 13.2 / sm_89 + compute_75）。
  实测 `gpu_cpu_parity` 中 transform16 0/41472 字节差、CLI CPU/GPU 视频首帧逐字节一致。
- **Eclipsa 动态预览同步**：`analyze-eclipsa` 的 SDR 分支不再用「线性 × 峰值」，改为
  与导出同式 `tone_target(lin, m=峰值/白点, rolloff) × 参考白`（`--rolloff`，默认 0.45；
  video.html 的 `agtmAnalysisSettings()` 透传，滚降变更会重算窗口表）。attach 侧分析的是
  **已滚降的 HDR10 基带**（PQ/HLG EOTF），不需要该参数。
- **验证**：`node tests/verify_video_rolloff.js`（纯白帧：rolloff 0/0.45/1 白点 PAM
  0.406/0.673/1.000，预览 PQ 码值单调递增，缺省=0.45）；
  `node_modules\electron\dist\electron.exe tests\verify_video_rolloff_preview.js`
  （真实 WebGL2：高光灰 217→239，页面滑块 0–1/0.45 存在）。
- **注意**：旧测试脚本 `tests/verify_video_*.js` 多数仍走 `tests/backend_test_util.js`
  （Kotlin 存档后端 + `pamBase64` JSON 协议），与现行 Rust `respondBytes` 二进制协议不匹配，
  本次未改动这些历史脚本；新验证脚本直接用 `hdrconv serve` + 二进制响应。

## 图片侧全局亮度（2026-11：亮度滚降 / 直接全局亮度 两模式共存）

- **约束（用户明确）**：在本次会话前的算法基础上，**只把亮度滚降参数改成实际全局亮度（尼特）**，
  **不得改核心算法**（`tone_target` / `tone_gain`、`m = tone_exposure(峰值/白点, y_max)` 的 y_max
  峰值锚定、Ultra HDR top-hat 局部高光与增益图量化全部保持原样；先前一版把 m 改成 G/参考白
  导致全局中调增益消失/只剩局部增益，已被否决并回退）。
- **参数换算**（`Settings.global_brightness_nits=Some(G)`，UI 已钳制 `[white,peak]`）：
  旧 `rolloff r` 的全局亮度 = `G = 参考白 + (峰值 − 参考白)·r`；
  反向 `ultra_hdr::global_brightness_rolloff(g, white, peak) = (g − white)/(peak − white)`。
  然后照旧传 `r_eff` 给 ICC 的 `convert.rs` 与 Ultra HDR 的 `compute_gain_map`；
  `global_brightness_nits=None` 直接用 `settings.rolloff`（旧 API/视频链路）。
- **两种 UI 模式（共存）**：image.html「亮度与色调 → 亮度模式」分段按钮 `#brightnessModeSeg`：
  `rolloff`（默认）显示 `#rolloffField`（`#rolloff` step 0.001 默认 0.45，`#rolloffValue`），并只读显示
  `#rolloffActualBrightness` = 实际全局亮度（尼特）= 参考白+(峰值-参考白)×rolloff，随参考白/峰值实时更新；
  `global` 显示 `#globalBrightnessField`（`#globalBrightness/#globalBrightnessValue` 尼特，整数，范围 [参考白,峰值]，
  HTML 初始标记 225，但首次切入时按当前实际亮度重填；峰值/参考白变化时保持绝对值、越界钳制）。切换按钮调用 `setBrightnessMode()`：
  按当前实际 G 连续换算（rolloff→global: G=round(实际亮度)；global→rolloff: r=(G-参考白)/(峰值-参考白) 保留 0.001）。
  `getCurrentSettings()` 二选一：rolloff 模式发 `rolloff`；global 模式发 `globalBrightnessNits`。参考白/峰值/输出格式变化
  调 `syncBrightnessControls()`。CLI `hdrconv --global-brightness <nit>` 仍可覆盖图片 rolloff；视频链路不读该字段。
- **GPU**：CUDA DLL/内核未改（已还原为 HEAD）；`gpu.rs` 的两个图片入口只多做同一 `G→r_eff` 换算，
  仍调用原 `_v2` / `_bcurve`；旧 DLL 也无需更新符号。
- **验证**：`cargo test` 新增 ICC / Ultra HDR 两单测：全局模式输出与「同 Settings 改用旧 rolloff=r_eff」
  逐字节一致；并断言不同 y_max 的中灰输出仍不同（证明核心锚定未动）。GPU/CPU parity 新增全局亮度组。
  `node tests/verify_image_global_brightness.js`（滚降模式 r=0.45 实际亮度、直接模式白端≈G、越界钳制、Ultra HDR maxBoost）；
  `node_modules\electron\dist\electron.exe tests\verify_image_brightness_modes_ui.js`（真实 image.html：模式切换显隐、
  默认滚降 0.45 显示实际 336.7 尼特、切换 G=round(336.65)=337、全局模式改峰值保持 G、参考白/范围钳制、
  切回滚降 r=(G-参考白)/(峰值-参考白) 保留 0.001、滚降模式改峰值/系数时实际亮度实时更新）。

## 视频侧同步双模式亮度控制（2026-11，核心零改动）

- **范围**：只改 `views/video.html`（与类型/文档/测试）；Rust、CUDA、`video_converter.js`、`main.js`、Eclipsa 注入与元数据算法全部未改。
- **UI**：视频页「峰值亮度与参考白」新增 `#videoBrightnessModeSeg` 分段按钮（`rolloff` 默认 / `global`）。
  - `rolloff`：显示 `#rolloffParam`（`#videoRolloff` step 0.001、`#videoRolloffValue` 三位小数，默认 0.450），
    只读显示 `#videoRolloffActualBrightness` = **实际基带全局亮度** `G = 参考白 + (峰值-参考白)×rolloff` 尼特，随峰值/参考白实时更新。
  - `global`：显示 `#globalBrightnessParam`（`#videoGlobalBrightness/#videoGlobalBrightnessValue` 整数尼特，范围 `[参考白,峰值]`），
    绝对保持 G、越界钳制；初始 HTML 值225但首次切入按当前实际 G 重填。
  - `setVideoBrightnessMode()` 按当前实际 G 连续换算（全局→滚降 r 显式四舍五入到0.001）；
    `syncVideoBrightnessControls()` 在峰值/参考白变化时钳制全局模式或刷新滚降实际亮度；
    峰值/参考白/模式/全局亮度的 input 事件均触发预览刷新，相关消费者另加 `scheduleAgtmAnalysis()`。
  - `#videoBrightnessScopeNote` 由 `applyContentControls()` 内 `updateVideoBrightnessScopeNote(isEclipsa,outTf)` 更新口径：
    Eclipsa 输出明确写“基带全局亮度（ST 2094-50 逐窗动态映射前）”；HLG 写 1000 nit 参考显示器口径；PQ 写基带绝对亮度。
- **唯一出口 `currentRolloff()`**：rolloff 模式直接返回系数；global 模式 `r_eff=(G-参考白)/(峰值-参考白)`（峰值≤参考白返回0）。
  四个消费者全部只认它：① 转换按钮内联 `settings.rolloff` → `/video-frame` 基带重建与导出；
  ② `agtmAnalysisSettings().rolloff` → `main.js --rolloff` → `analyze-eclipsa` SDR 窗口预分析；
  ③ `applyContentControls()` 的 `HdrPreviewMedia.applyContent({rolloff})` 实时预览；④ `agtmAnalysisKey(settings)` 含 effective rolloff（G/峰值变化触发重算）。
  `settings.globalBrightnessNits` 不下发视频链路；后端已有字段保持不动。`attach-eclipsa` 不接收 r/G：
  它对已编码基带测 YMAX → MaxCLL/Hbaseline 自动反映实际基带；`refWhiteNits` 仍取参考白 `whiteNits`，不改成 G。
- **验证**：新增 `tests/verify_video_brightness_modes_ui.js`（headless Electron 加载真实 video.html：默认 r=.450/实际336.7、
  切全局 G=337、G=225 时 r=22/297、峰值500→1000 保持 G225 且 r=22/797、白点300钳制 r=0、切回滚降 r=.214/实际449.8、
  峰值1000→500 实际342.8、r=.5 实际400.0、currentRolloff==agtmAnalysisSettings.rolloff、缓存键随 r 变、Eclipsa 口径提示）。
  既有 `verify_video_rolloff_preview.js` 更新步进断言为0.001后通过；后端 `verify_video_rolloff.js`/Rust 核心未改。

## 视频侧补移植亮度域伽马（2026-11，imageGamma）

- **遗漏修复**：图片页的「伽马（中调明暗）」`image_gamma` 未随亮度双模式同步到视频侧；现补上，语义与图片侧一致：
  `tone_target` 先 `y^γ`（γ 钳制 0.1~2，默认 1.0）再走原 B 曲线，只改亮度不改色度；与旧逐通道 `settings.gamma` 分开
  （视频 UI 的 `gamma` 仍固定 1.0，默认 imageGamma=1.0 时视频输出与原行为逐值一致）。
- **Rust**：
  - `ultra_hdr::reconstruct_linear_hdr_transform` 与 `video_direct_preview_rgba` 的 `tone_gain(..., settings.image_gamma)`；
  - `EclipsaOptions.image_gamma`（默认1.0）+ `eclipsa.rs` SDR analyze 分支 `tone_target(lin,m,rolloff,image_gamma)`；
  - CLI `analyze-eclipsa --image-gamma` 与 `video --image-gamma`；`VideoOptions.image_gamma`→`Settings.image_gamma`；
  - 仅 `video.rs` CLI GPU 路径：旧 GPU 内核 tone_gain 固定 gamma=1.0，`image_gamma≠1` 时 `gpu_ok=false` 强制 CPU 回退
    （默认1.0 时 GPU 行为与 parity 测试不变；Electron `/video-frame` 本来走 CPU）。
- **JS**：
  - `video_converter.js` 将 `settings.imageGamma`（缺省1.0，钳制0.1~2）随 `/video-frame` 的 `imageGamma` 下发；
  - `main.js` analyze-eclipsa 透传 `--image-gamma`；
  - `views/hdr_preview_media.js` GLSL/CPU 的 `toneTarget(y,m,rolloff,gamma)` 加 `y^γ`，新增 `tone_image_gamma` uniform/state.imageGamma，
    `applyContent({imageGamma})` 接收；默认1.0。
  - `views/video.html` 增 `#videoImageGamma/#videoImageGammaValue`（range/number 0.1~2 step0.01 默认1/`1.00`），
    `currentImageGamma()`；`agtmAnalysisSettings()`、导出 settings、`applyContent` 全部带同一值；`agtmAnalysisKey` 增 `settings.imageGamma`；
    input 事件即时刷新预览并 `scheduleAgtmAnalysis()`。
- **验证**：Rust 新增 `video_reconstruct_uses_image_gamma_on_midtones`（0.8/1/1.2 中灰单调、白端不变）；cargo test 31 passed；
  GPU parity 默认 gamma 仍通过。扩展 `tests/verify_video_brightness_modes_ui.js` 验证伽马 UI/当前值/AGTM设置/缓存键；
  新增 `tests/verify_video_image_gamma_preview.js`（真实 WebGL2：中灰 0.8→209、1.0→173、1.2→139 灰阶，三通道一致）。

## 视频侧 HDR10+PQ 伽马语义对齐（2026-12）

- **问题**：HDR10+PQ 时「传递函数」下拉仍按旧的合并语义同时当输入解读，SDR 源选 PQ 输出会把 SDR 码值按 PQ 解码；
  其余三种组合（HDR10+HLG、Eclipsa+PQ、Eclipsa+HLG）的输入解读都是源探测值（SDR/未标→HLG），因此同一伽马在
  HDR10+PQ 下作用在 PQ 暗场线性光上，观感/数值与另外三种不一致（中灰 γ=1.0 从 90 掉到 24）。
- **修复**：`views/video.html` 的输入解读与输出编码彻底分家（Eclipsa 原本已如此）：
  `resolveVideoSignalSelection()` 统一解析——`tf = autoInputSignal.tf || 'hlg'`（始终跟源，不再被下拉改写）；
  `outTf = Eclipsa ? vEclipsaTf : (下拉 pq/hlg ? 下拉 : 源传函)`，只决定输出曲线。预览 `applyContentControls()`、
  导出 `doConvertVideo()` 全部改用同一函数；`inputTransfer` 固定源解读，`outputTransfer` 取所选输出曲线。
  下拉改名「传递函数（输出编码曲线）」，移除“SDR+PQ 会发暗”的过时警告；`auto` 不再被固化成源传函。
- **验证**：新增 `tests/verify_video_gamma_output_combos.js`（真实 WebGL2 + 真实导出点击 + ipcMain 捕获 settings）：
  四种组合在 γ=0.8/1.0/1.2 下预览均为 126/90/67 且逐值一致；导出的 `inputTransfer` 均为 hlg、仅 `outputTransfer`
  随曲线变化、`imageGamma` 同值；HDR PQ 源四种组合输入解读均为 pq、输出曲线仍可独立选 hlg/pq。

## 逐帧链路优化历程（本次核心工作）

按时间顺序记录，每步的原因和教训：

1. **去 base64**：`/video-frame` 原以 base64 字符串返回 PAM（+33% 体积 + 编解码 CPU）。改为后端按 `outputPath` 直写 PAM 文件，响应回 `{ok}`。
2. **逐帧并发池**：原串行 for 循环逐帧等待。改为有限并发池 `FRAME_CONCURRENCY`（默认 `min(8, 核数)`）。
3. **并发模型调整**：原"前端 4 并发 × 后端每帧内部 8 线程 = 32 线程超订 8 核"。改为**帧级并发 8 × 帧内单线程**（`UltraHdrEncoder.kt` 两个 reconstruct 函数 `threadCount = 1`），8 线程恰好吃满 8 核。图片链路（`computeGainMap`/`videoDirectPreviewRgba`）仍保留帧内多线程（单次调用场景，勿改）。
4. **二进制传输 + 主进程异步写盘**：`/video-frame` 默认 `respondBytes` 直接返回原始 PAM，主进程 `httpBinary()` 收 Buffer 后异步写盘。**但注意**：异步写盘无界堆积会内存爆满（磁盘写慢于 HTTP 接收），必须**有界**——最终方案是 worker 内 `await` 写盘完成再取下一帧（在飞 Buffer 上限 = 并发数 × 帧大小）。
5. **PAM 管道化（关键）**：PAM **不再落盘**，逐帧完成后按帧序号写入 ffmpeg 编码器的 stdin（乱序帧用 Map 缓冲 + `nextIdx` 指针保序）。SSD 写入从 ~20GB/次降到 ~1-2GB（只剩 PNG 帧 + 最终 mp4）。CPU 不再等磁盘写，负载平稳。
6. **CUDA 解码**：解码阶段 `-hwaccel cuda`（NVDEC），按输入编码（`cuvidCodecs` 集合：h264/hevc/av1/mpeg2video/mpeg1video/mpeg4/vc1/vp8/vp9/mjpeg）决定是否尝试，失败自动回退 CPU 软解并打日志（`[video] 解码使用 CUDA 硬件加速（codec）` / `[video] CUDA 解码失败...`）。
7. **编码器探测**：管道流不可重放，必须在启动前确定编码器。`encoderAvailable()` 查 `-encoders` 列表 + **实际试编码一帧**（320x240 + yuv420p10le；**不能用 2x2**，低于 NVENC 最小尺寸会误判 nvenc 不可用导致回退 CPU）。

### 踩过的坑（务必记住）

| 坑 | 现象 | 修复 |
|---|---|---|
| 管道空探测 | `Could not find codec parameters ... (Video: none, none)` | **`-f pam_pipe`**（专用 PAM 管道解复用器，不依赖探测）；`image2pipe` 需要探测具体图片格式，管道空时必失败；加 probesize/analyzeduration 无效 |
| `-start_number` 给 image2pipe | `Option start_number not found` | 仅 `image2`（文件序列）支持；管道流删除该参数 |
| 编码器启动过早 | 同上管道空探测 | **延迟启动**：`feedPam` 里第一帧数据在手（`frameBuf.has(nextIdx)`）时才 `startEncoder()`，spawn 后立即写第一帧 |
| 写已关闭管道 | `Error: write EOF`（曾崩溃主进程 / 掩盖真实错误） | stdin 挂 `error` 监听；`writeStdin` 写回调**忽略 write EOF**（编码器退出的副产物），真实错误由 `close` 事件统一报告（退出码+stderr）；`pendingWrites` 集合在 error/close 时唤醒挂起写入防挂死 |
| nvenc 探测用 2x2 | `InitializeEncoder failed: invalid param (8)`，误判回退 x265 | 探测帧用 320x240 |
| 异步写盘无界 | 200 帧内存爆满卡顿 | worker 内 await 写盘（有界） |
| detached DevTools 阻止退出 | 关窗口后后端 JVM 残留 | `win.on('close')` 里 `closeDevTools()`，让 `window-all-closed` 正常触发 |
| 主进程未捕获异常 | 偶发崩溃 | `process.on('uncaughtException'/'unhandledRejection')` 全局兜底只记录不崩溃 |

## 当前逐帧链路（最终形态）

```
ffmpeg 解码(-hwaccel cuda 尝试→软解回退) → PNG 帧(落盘 tmpDir)
→ 后端 /video-frame(8 并发, 帧内单线程) 返回原始二进制 PAM
→ 主进程按序号写入 ffmpeg 编码器 stdin(-f pam_pipe, 延迟启动, 不落盘)
→ silent_hdr.mp4 → 合并原音频 → 注入 mdcv/clli 盒子 → 清理 tmpDir
```

## 前端相关

- **伽马/RGB 初值**：伽马初值 0.9→1（image/video 两页）；图片侧 RGB 通道控件已移除（由「输出色域」取代），视频侧固定 1:1:1
- **导入新项目重置**：`resetCompareForNewProject()`（image）/`resetVideoCompareForNewProject()`（video）在导入新素材时重置对比舞台（跳回并排）+ 重置左下进度条（单张/批量/视频）
- **icon-btn 禁用态**：`.icon-btn:disabled { opacity: 0.38 }`，hover 排除 `:disabled`
- 转换中返回按钮锁定（`btnBackHome*`.disabled）

### 类型检查（2026，阶段 0）

- **命令**：`npm run typecheck`（= `node tests/check_types.js`，跑 `tsc --noEmit`）。**不产出文件、不影响运行时**，可以随时跑。
- **契约单一事实来源**：`types/ipc.d.ts`（`HdrIpc.*` 全局可见）+ `types/globals.d.ts`（`window.electronAPI` / `HdrPreviewMedia` / md3 全局）。
  改 IPC 的 payload 形状时，**同时改这里和 `preload.js`**——`preload.js` 首行有 `// @ts-check`，其 `electronAPI` 带 `@type {HdrIpc.ElectronAPI}`，两者不一致会直接报错。
- **checkJs 是逐文件 opt-in**：`tsconfig.json` 里 `checkJs: false`，需要校验的 `.js` 在**首行加 `// @ts-check`**。
  全局打开会一次暴露 62 个既有问题（清单见 `docs/TS_MIGRATION_zh.md`），门禁当场变红；逐文件加就是"棘轮"。
- **`tsconfig.json` 必须 `pretty: false`**：`pretty: true` 会强制彩色输出（即使重定向到管道也带 ANSI 转义码），导致 `check_types.js` 匹配不到错误行，门禁永远"通过"。
- **迁移路线与待修清单**：`docs/TS_MIGRATION_zh.md`（6 个阶段；渲染层内联脚本是主体，约 2500 行，且几乎无自动化测试覆盖）。
- **工具链版本（2026-10 升级）**：Electron 33.4.11 → **44.9.3**（Chromium 130 → 152）、electron-builder 26.15.3 → 26.18.0、TypeScript 6.0.3 → **7.0.2**（原生编译器）、sharp → 0.35.5；
  `tsconfig.json` 的 `moduleResolution` 由 `node10` 改为 `node16`（TS 7 已移除 node10），`@types/node` 显式声明 `^24.9.0`（此前仅靠 electron 的传递依赖被 hoist）。
  升级后 `npm run typecheck` 通过，开发态与打包态冒烟正常（preload 29 个 API 暴露、同步主题 IPC 可用、Rust 后端正常拉起）。
- **升级后复测 HDR 画布**（Electron 44.9.3 / Chromium 152）：`HTMLCanvasElement.configureHighDynamicRange` 仍需 `appendSwitch('enable-features','CanvasHDR')` 才存在（默认 `undefined`），`navigator.hdr` 仍为 `undefined` —— 原结论不变，详见 `docs/HDR_PREVIEW_INTEGRATION_PLAN_zh.md` §3.12。

### 系统主题色接线（2026-09 修复）

- **问题**：`views/md3.js` 的 `applySystemTheme()` 一直读不到系统主题 —— `preload.js` 从未暴露
  `getSystemTheme()`/`onSystemTheme()`，`main.js` 也没引入 `systemPreferences`/`nativeTheme`。
  于是永远走硬编码兜底色 `#006FC4`（本机恰好 == 真实 accent `006fc4e3`，所以表面看"是对的"）。
  **同时三个页面的 `<html data-theme="dark">` 是硬编码的 → 深浅色跟随也从未生效**（浅色系统下也渲染深色）。
- **修复**：新增 `system_theme.js`（`readSystemTheme` / `broadcastSystemTheme` / `registerSystemTheme`），
  `main.js` 在创建窗口前 `systemTheme.registerSystemTheme()`；`preload.js` 暴露两个方法；`md3.js` 把
  `applyAccent()` 挪到 `setAttribute('data-theme')` 之后。
- **两个坑（务必记住）**：
  1. **必须用 `sendSync` 同步取值。** `md3.js` 写的是 `var st = api.getSystemTheme()`（**无 await**）；
     换成 `invoke`（Promise）会让 `st.accentColor` 变 `undefined` → 静默回退硬编码色。服务端用 `ipcMain.on` + `event.returnValue`。
  2. **`accentColor` 必须带 `#`。** `systemPreferences.getAccentColor()` 原生返回 8 字符 `'RRGGBBAA'`（不带 `#`），
     而 `md3.js` 只在 `length === 9` 时裁 alpha、`hexToHsl()` 按 `slice(1,3)` 取位 → 透传 8 位串会得到错误调色板。由 `system_theme.js` 补 `#`。
- **打包注意**：`package.json` 的 `build.files` 是白名单，新增模块**必须登记** `system_theme.js`，否则打包后缺模块。
- **验证**：`node_modules\electron\dist\electron.exe tests\verify_system_theme.js`
  （覆盖同步性、`#` 前缀、与系统值一致，以及强制 `nativeTheme.themeSource='light'` 后页面**实时**跟随：`--primary` `#8fceff`→`#0079d6`）。
- **为什么抽成独立模块**：standalone 的 Electron 测试脚本不加载 `main.js`；逻辑写在 `main.js` 里会让测试无法注册同一份实现
  （实测表现为 `sendSync() ... without listeners` 并挂死）。

### 已修复的真实缺陷（2026-09）

- **`fs.watch` 的 `interval` 是非法选项**：`interval` 属于 `fs.watchFile`；`fs.watch` 在 Windows 走
  `ReadDirectoryChangesW`（事件驱动）不接受它，Node **静默忽略** → 想设的 200ms 间隔从未生效。
  已删（真防抖是 `setupDevReload` 里 150ms 的 `reloadTimer`）。**记住：`fs.watch` 没有 interval。**
- **`convert-video` 丢 `encoder`**：`video_converter.js` 返回了 `encoder`（实际生效的、降级后的编码器），
  但 `main.js` 的 handler 没回传 → `video.html` 的 `r.encoder || currentEncoder()` 永远走 fallback，
  界面显示"请求的编码器"而非"真正用上的"（nvenc 不可用降级 x265 时看不出来）。已三个分支都回传。
- **`httpJson()` 不检查 statusCode**：后端 500 的 `{"error":"…"}` 会被当成正常值 resolve 给渲染进程
  （前端报"后端未返回图像"这类误导提示）。已改为 `>= 400` reject（与 `httpBinary` 一致）。
  实测：`/convert` 失败也返回 **200** + `{success:false}`（不受影响）；`/preview` 失败返 **500**；
  请求体畸形返 **422** 明文。前端这两处本就有 try/catch，无回归。
- **`#vSdrPqWarn` 元素从未存在**：JS 引用并控制显隐，但 HTML 里没有 → 提示永不显示（死代码），
  且 `tests/check_inline_syntax.js` 一直失败。已按同面板 `#vEclipsaOutputNote` 的样式补齐。
- **`tests/backend_test_util.js` 的 `stopping` 未声明** → `process.on('exit')` 里抛 ReferenceError，
  异常退出时 `stopBackend()` 不执行、遗留 java 进程。已补声明。

## 图片色彩空间（2026 决策：原汤化原食）

- **Ultra HDR 主图不再默认转 Display-P3**：主图像素保持原始输入，主图 ICC 按输入检测空间选定——
  优先沿用原图嵌入 ICC（JPEG APP2 / PNG iCCP，Rust 已支持 PNG iCCP 解压），否则程序化生成（sRGB/P3/Adobe/Rec.2020/DCI-P3/ProPhoto 各自主色 + 传递函数）。
- 输入色彩空间检测扩展（Rust `colorspace.rs`）：sRGB / Display-P3 / Adobe RGB / Rec.2020 / DCI-P3 / ProPhoto + Unknown（按 sRGB 假设）。
  **Rec.709 基色与 sRGB 相同**（BT.709 primaries == sRGB primaries），ICC 主色匹配无法区分 → 归并到 Srgb。
- 旧 `primary_srgb` 开关保留兼容语义（强制 sRGB 主图 ICC）。

## 图片亮度增益：Ultra HDR / ICC 统一 B 曲线（2026-10）

- **Ultra HDR 默认走 B 方案**：`compute_gain_map` 只保留 B——全局 `tone_target` / `tone_gain`
  （中调抬升 + 白点滚降）+ 局部镜面高光推到峰值；旧 A（纯明度、白点=峰值）与 C（BT.2408 锚定）
  分支及 `HDRCONV_GAIN_MODE` 环境开关已删除。
- **峰值亮度默认值统一 500（2026-10）**：`Settings::default()`、CLI `--peak`、`/convert` 缺省
  （原 1000）、视频 CLI/JS `DEFAULT_PEAK_NITS`（原 1000）、图片页三格式 EV（统一 1.30，原 Ultra HDR 1.56≈600）、
  Eclipsa attach `--max-cll` / `EclipsaOptions::max_cll`（原 574）全部改成 **500**（= 203×2^1.3EV）。
  显式传参不受影响；`hdrconv video` / `attach-eclipsa` 等的旧默认值（1000/574）一并统一。
- **白点滚降系数 `settings.rolloff`（0~1，默认 0.45）是 ICC 与 Ultra HDR 共用参数**：
  `convert.rs` 的 png/jpg_icc 路径同样调用 `tone_gain`；1=白点到峰值，0=白点不提亮。
  UI 位置：图片页「亮度与色调 → 白点滚降系数」。
- **亮度域伽马回归（2026-10）**：`settings.image_gamma`（0.1~2，默认 1.0；UI 图片页「伽马（中调明暗）」，
  JSON `imageGamma`，CLI `--image-gamma`）。实现：`tone_target` 先做 `y^γ` 再走 B 曲线（**只改亮度、
  色度不变**），ICC 与 Ultra HDR 增益图共用 → 两条链路亮度仍一致（实测 γ=0.8/1.0/1.2 比值 0.97–1.02）。
  与 `rolloff` 不重合：γ 动暗部/中调斜率，白点（y=1）不动；rolloff 只动 y>0.3 的高光端/白点。
  γ<1 时曲线会把中调顶过峰值 → ICC 侧增益加 `.min(tone_m)` 与增益图侧 `g.min(m_eff)` 对齐（否则 γ=0.8
  时 ICC 比 Ultra HDR 亮 ~1/4）。注意与 `settings.gamma`（视频/legacy 逐通道伽马，会改饱和度）分开。
- **ICC 输出色域**：图片页原「高级参数 · RGB 通道」已移除，替换为「输出色域」（BT.2020 / Display P3 / sRGB）。
  `convert.rs` 按 `settings.output_gamut` 做 BT.709→输出色域矩阵；BT.2020 用现成 `2020_profile.icc`，
  **P3/sRGB 程序化生成 PQ profile**（主色 + PQ `curv` + `cicp`，不能用只有 sRGB TRC 的 P3/sRGB ICC）。
  iCCP 名称由硬编码 `BT.2020` 改为通用 `ICC`。Ultra HDR 主图仍「原汤化原食」，该选项对其不生效（UI 自动隐藏）。
- **GPU**：2026-10 已**完全同步**（CUDA `_v2` / `_bcurve`，见下节「CUDA 图片链路同步」）；
  此前 `try_gpu_rec2020_pq` 恒回退 CPU、增益图未同步局部高光的缺口已关闭。
- **自动估算已彻底移除**：图片/视频页按钮与建议卡、`/estimate` 端点、Rust `estimate_hdr_intensity`、
  preload/类型、CSS 全部删除。视频侧旧「Ultra HDR 式」逐帧增益图链路此前已清理，本次确认无残留。

## 图片色域拓展（gamut extension，2026-10）

- **ICC 路径（png / jpg_icc）新增色域拓展**：`settings.gamut_expand`（0..1，默认 1.0；CLI `--gamut-expand`，
  JSON `gamutExpand`）在 `convert.rs::apply_hdr_rec2020_pq` 的 `tone_gain` 之后、输出矩阵之前：Oklab 里
  保持色相/明度，按 `C_max(目标,L,h)/C_max(sRGB,L,h)` 拉伸彩度（33×65 预计算表 + 双线性；逐像素二分不可接受）。
  0 = 旧的纯 colorimetric 行为（切色域只换容器、观感不变）。
- **实测**：BT.2020 红 0.259→0.315、P3 红 0.259→0.304（= P3 色域边界）；灰/白逐字节不变；
  1080p 单张 86→111 ms（+29%）。sRGB 输出走恒等矩阵，直接跳过建表。
- **Ultra HDR 刻意不做**：增益图是单通道 log2 增益、对 R/G/B 乘同一系数（只改亮度），且规范规定
  HDR 图色彩空间 = SDR 主图色彩空间（主图 ICC）。注释写在 `ultra_hdr.rs::encode_ultra_hdr`，
  `lib.rs::encode_image_bytes` 对 Ultra HDR 提前返回（连 Rec.2020/PQ 变换都不做）。
- 调研报告：`docs/GAMUT_IMAGE_VS_VIDEO_zh.md`（结论：视频侧「色域」是 assign/输入解读，图片侧是 convert；
  实测视频 in=2020 会把 709 素材混合色推到 +44%~+89% 彩度 = 假拓展）。
- **仍未做**：ICC 路径不消费 `colorspace::detect` 的输入色域（P3 源按 sRGB 解码，实测掉 15–19% 彩度）。

## CUDA 图片链路同步（2026-10：B 曲线 / 输出色域 / 色域拓展 / 增益图局部高光）

- **背景**：2026-10 的两次图片改造（统一明度 B 曲线、输出色域、色域拓展、`image_gamma`、峰值默认 500）
  只落在 Rust 侧，CUDA 内核仍是旧的「RGB×曝光 → 伽马 → Rec.2020」。为防 GPU/CPU 产物分叉，
  `try_gpu_rec2020_pq` 与 `try_gpu_compute_gainmap` 当时**硬编码回退 CPU**（回归测试断言返回 None）。
  本次把两份算法同步进 CUDA 并重新启用（仍由 `HDRCONV_GPU=1` 显式开启）。
- **ABI 用新符号，不改旧签名**（关键决策）：
  - `hdr_ffi_apply_hdr_rec2020_pq_v2(rgba,w,h,peakNits,whiteNits,rolloff,imageGamma,outGamut,expand,table,nL,nH,out)`
  - `hdr_ffi_compute_gainmap_bcurve(rgba,w,h,peakNits,whiteNits,rolloff,imageGamma,gm8,outMinMax)`
  旧 `hdr_ffi_apply_hdr_rec2020_pq` / `hdr_ffi_compute_gainmap` 保留（Kotlin JNI 兼容，Rust 不再调用）。
  新符号在 Rust 侧是 **optional**：旧 DLL 缺符号 → 只该入口回退 CPU，其它 GPU 入口照常；
  若直接改旧名字的签名，换 DLL 时会按新签名读旧参数 → 静默错值/崩溃。
- **内核分工**（`backend/cuda/jni/hdr_gpu_jni.cu`）：
  - ICC 链路：`kImgLinearizeMax`（sRGB→线性 + 块最大亮度，峰值锚定 `m = 曝光/y_max`）
    → `kImgToneExpandPq`（`tone_gain(y,m,rolloff,image_gamma).min(m)` → Oklab 色域拓展 →
    输出色域矩阵 → `PQ(x*white/10000)`）
  - 增益图：`kLumMax`（亮度 + 块 argmax）→ `kMorphH/V`（可分离腐蚀→膨胀 = 开运算 top-hat，
    半径 `min(3,(min(w,h)-1)/2)`，与 CPU 同规则）→ `kSpecular`（含「最亮点 spec>0.05 → 1」）
    → `kGainB` → 复用 `kGainMapPhase2` 量化
- **色域拓展查表不重复实现**：33×65 边界比表由 Rust `convert::GamutExpandTable` 构建并**缓存**
  （`cached_gamut_table`，按输出色域名 key）；CPU 用 f64 表，GPU 由 `gamut_expand_f32()` 转 f32 上传。
  两处共用同一份预计算，避免「CUDA 侧再写一遍二分」造成漂移。
- **输入解读**：GPU 固定 sRGB / BT.709；`InputCodec::is_default()==false`（PQ/HLG/其它输入色域）→ 回退 CPU。
- **实测（RTX 4060 Laptop，4K 3840×2160，release）**：ICC 链路 CPU 471ms → **GPU 33ms（14.4×）**；
  增益图 CPU 1099ms → **GPU 202ms（5.4×）**。8-bit 差异 ≤1，约占 0.02% 字节（PQ 陡趾处 float32 舍入）。
- **回归**：`cargo test --features gpu --test regression gpu_cpu_parity -- --ignored --nocapture`
  覆盖 10 组 ICC 参数（rolloff 0/0.45/1、image_gamma 0.8/1/1.2、2020/p3/srgb、expand 0/0.5/1、峰值 500/1000）
  + 5 组增益图参数（含 `gain_scale=4`）；断言 ICC 8-bit 最大差 ≤2、增益图像素 ≤2 且 min/max 元数据一致。
- **踩坑**：`THREADS` 宏必须定义在内核之前（新内核用 `__shared__ float sval[THREADS]`，原来只在 JNI 段定义）；
  `hdr_gpu_ffi.dll` 是**入库二进制**（打包 `backend/cuda/**` + asarUnpack），改内核后必须重跑
  `jni/build_ffi.bat` 并一起提交，否则源码/产物不一致。

## Eclipsa 分段参数（2026）

- 分窗策略 UI（video.html）：`scene`（镜头切）| `uniform`（均分 N 窗），已暴露镜头切灵敏度 `sceneThreshold`（0.1~1，默认 0.4）与最小窗时长 `minWindowSec`（默认 0.5s）——main.js Rust CLI 路径与 video_converter.js JS 路径均透传。
- 官方（SMPTE PCD2）不限制窗口时间粒度；scene 默认合理（与镜头对齐）。

## Eclipsa 输出必须 HDR10（2026 决策 + 踩坑）

- **Eclipsa（ST 2094-50/AGTM）的基带传函必须是 PQ（HDR10）**：分析端（`eclipsa.rs` / `st2094_50_inject.js`）
  用 `pq_eotf(YMAX/1023)` 把逐帧 YMAX 10-bit 码值换算成尼特 → 每窗 MaxCLL/Hbaseline。基带换成 HLG 后
  PQ EOTF 在 `V^(1/m2) < c1`（即 YMAX/1023 < 0.972 → 10-bit 码值 < ~995）时直接钳 0 → 全片 Hbaseline=0，
  导出的"Eclipsa"动态元数据全部失效（实测：SDR 素材 + 内容信号默认 HLG → 输出 CICP 12/18/9（P3/HLG）
  + AGTM 200 条，hdr-explorer 能读到 SEI 但元数据无意义）。
- **色域保持可选（不锁 BT.2020）**：输出传函锁定 PQ；色域 P3 / BT.2020 均可（其余回退 BT.2020）。
- **元数据增益应用空间随输出色域声明**：BT.2020 → 紧凑 C.3.8 参考白配方（字节不变，兼容既有产物）；
  **P3 → 通用分支（chromaticities_mode=1）**，两条 ALTR 曲线与 C.3.8 配方合成逐点一致
  （全负 gain、sign=-1，通用分支可精确表达）——`st2094_50.rs reference_white_app_info_with_gain_space`；
  前端 `outputPrimaries`、main.js `--primaries`、`video_converter.js`/`st2094_50_inject.js` 同步透传。
- **⚠️ 解析器踩坑**：Rust `parse_adaptive_tone_map` 通用分支在 `has_common_curve=0`（独立曲线）时
  曾错误地把第一条曲线的 x/ncp/pchip 当 common 复用（hdr-explorer 仅在 common_curve=1 分支复用），
  导致多 ALTR 独立曲线载荷解析错位；已修正（`parse_gain_curve(r, None)`），并新增
  `p3_gain_space_roundtrip_matches_recipe` 回归测试。
- **前端锁定（2026）**：输出格式 = Eclipsa 时「传递函数」下拉锁定为 **PQ / HLG 两选一**（其余选项置灰，
  值=输出编码传函；`vEclipsaTf` 记录），「色域」保持可改；**输入解读自动跟随源**（`autoInputSignal`，
  SDR 默认 HLG）——预览与导出都用自动输入传函，避免 PQ 解读 SDR 素材导致发暗/过曝、预览与导出不一致
  （`applyContentControls` / `doConvertVideo` 在 `vInputTransferLocked` 时绕过下拉取 `autoInputSignal.tf`；
  退出 Eclipsa 恢复原值）。预览在所选传函（PQ/HLG）导出呈现域 + 显示端**软膝色调映射**（tanh 软滚降
  替代硬钳 dispPeak/203，消除大片死白/过曝）。
- **基带传函 **PQ / HLG 两选一**（2026）**：Eclipsa 输出传函不是强制 PQ——前端 Eclipsa 时「传递函数」下拉
  锁定为 PQ/HLG 两选一（其余置灰）；分析端（`eclipsa.rs` / `st2094_50_inject.js`）**按基带传函换算亮度**：
  PQ → `pq_eotf(YMAX/1023)`；**HLG → `hlg_eotf_scene` + BT.2100 参考显示器 OOTF（1000·E^1.2，
  0.75 码值 ≈ 203 尼特漫白，BT.2408 锚点）**。HLG 基带若仍按 PQ EOTF 分析会得到全 0 失效元数据
  （同前踩坑）。CLI `attach-eclipsa --transfer pq|hlg`，主进程/JS 路径同步透传。
- 原生 HDR10（非 Eclipsa）输出不受影响：内容信号选 HLG/P3 仍可导出 HLG/P3 HDR（所见即所得）。
- **🐞 修复 + 收敛：Eclipsa 选项无法传参预览 + 预览/导出不对齐 + SDR 锁 HLG（2026）**。
  旧版三个问题：(1) 渲染端 `out_pq`(bool) 让 PQ/HLG 走同一分支，选 HLG 与选 PQ 渲染相同；
  (2) HDR10 + 下拉 PQ 时预览走硬钳，导出走 PQ 编码——观感永远对不上；
  (3) Eclipsa 锁定时 SDR 内容下拉被强制成 hlg，PQ 不可选。
  **修复后语义**（WYSIWYG + 收敛）：
  - **下拉只留 auto / pq / hlg**（sRGB/rec709/gamma/lin 移除，视频侧不需要；与图片页分工不同）
  - **输入解读 vs 输出编码严格分家**：
    - 输入解读 = EOTF（解码）：Eclipsa 锁定时**永远跟源**（不当 SDR 当 PQ 码解码 → 必发暗）；
      非 Eclipsa：auto → 检测；否则下拉（HDR10 + 下拉 pq = 用户显式选 PQ 解读）
    - 输出编码 = OETF（呈现）：Eclipsa 锁定取 `vEclipsaTf`；HDR10 取下拉（pq/hlg）或 auto 跟检测
  - **预览/导出同链路**：预览 `outTf` 与 `settings.outputTransfer` 同源计算（`applyContentControls` ↔ doConvertVideo）
  - **A1 方案 SDR + PQ**：提示不阻止（PQ EOTF 绝对亮度，SDR 1.0 = 100 nit 解读为 10000 nit → 发暗约 6.6 EV）
  - **Eclipsa 锁定**：auto 置灰（输出编码必须明确），pq/hlg 都允许（SDR + PQ 由 UI 提示）
  - **渲染区分**：`out_tf` int（0/1/2），PQ 归一化 10000 nit 绝对峰、HLG 归一化 1000 nit 参考显示器；
    CPU 链与 GL 着色器同步。`eclipsa.rs` 同步归一（HLG ×10）防 Hbaseline 偏 -3.32 档
  **验证**：`cargo test` 40 passed；Electron + 真实 WebGL2 编译 link OK；
  像素扫描：低亮度三支路一致（在线性区），高光（gain=10）分化 硬钳=509 / PQ=501 / HLG=613
  （HLG 因参考峰低相对亮），切 PQ↔HLG 在 HDR 高光素材上有可见差异。
  ⚠️ **当前 Eclipsa + SDR 行为**：预览/导出对齐（SDR×peak/white 提升），但 SDR→PQ 仍是少见用法
  （多数播放器不识别 SDR 码值按 PQ 编码会当黑场），典型用法仍是 SDR → HLG 或 auto。
- **🐞 修复：SDR 源在预览里发暗（2026）**。根因：`hdr_preview_media.js buildState` 给 SDR 源
  增益 `st.gain = 1`（无提升），而 PQ 编码是绝对的（1.0 码值 = 10000 nit），所以 SDR 0.2 (20 nit)
  → PQ 编码 0.2 → 解码 26 nit → 预览发暗 6.6 EV。导出端用 `peak = peakNits/whiteNits` 把 SDR
  白点提到 HDR 峰值（默认 4.93×），但**预览没有同步做这个提升**。
  修复：预览 `applyContent` 增 `sdrGain/whiteNits/peakNits` 三个参数；`st.gain` 对 SDR 源取
  `sdrGain`，对 PQ 源仍 `10000/203`，对 HLG 源仍 `dispPeak/203`。`applyContentControls` 同步把
  `peakNits/whiteNits` 算好传过去，与导出链路同源。
  验证：Electron + 真实 WebGL2 像素扫描——SDR 0.18 (18% 灰) 之前预览 46 (偏暗)，加 sdrGain 后
  103 (正常 18% 灰)；SDR 1.0 (白点) 之前 253 (发暗)，加 sdrGain 后 255 (白点对 1000 nit 头室)；
  调「峰值亮度」滑块预览立即跳亮（与导出同步）。
  配套：SDR+PQ 提示文案更新——之前是"会发暗"（已修），现在是"少见用法，播放器可能不识别"；
  颜色从红 (#f28b82) 改黄 (#f0c674)。
  ⚠️ 配套调整后 Eclipsa SDR 警告文案也要更新——发暗问题已修，警告是"少见用法提示"而非"会发暗"。
- **✅ 真 PQ/HLG 预览（2026，取代上面的「软膝色调映射」方案）**。用户定位到根因：
  **预览链路漏乘「参考白」**，与输出链路当初的 bug 同源。核对导出链路（权威）：
  - `convert.rs`：`scale = settings.white_nits / 10_000.0` → `pq_encode(r2020 * scale)`
  - `ultra_hdr.rs reconstruct_linear_hdr_transform`：`exposure = peak`（=peak_nits/white_nits），
    PAM = `clamp(r,0,peak)/peak` → **PAM 线性 = clamp(lr, 0, 1)**（exposure 在归一里约掉）
  - `video_converter.js` / `video.rs`：`zscale ... tin=linear:npl=${peakNits} t=smpte2084`
  - 合起来导出公式 = **`pq_encode(clamp(lr,0,1) × peak_nits / 10000)`**（内容白 → 峰值尼特）
  - `colorspace::InputCodec::to_linear` **只做 EOTF，不做 HLG OOTF**（有测试锚定 HLG 0.75→0.265）
  预览内部 `rgb` 的单位是**参考白**（1.0 = white_nits：PQ 源 ×10000/203、SDR 源 ×peak/white 后
  都归到这里），所以真编码必须是：
      `L_nits = rgb × white_nits` → **PQ: `pq_encode(L_nits/10000)`；HLG: `hlg_oetf(L_nits/1000)`**
  漏掉 `white_nits` 这一步，PQ 码值整体偏移——这就是「切 PQ 不对/像 HLG」的根因。
  **改动**（`views/hdr_preview_media.js` + `views/video.html`）：
  1. 着色器新增 `uniform float white_nits`；`out_tf=1/2` 分支改为真 PQ/HLG 编码
     （`ApplyOetf(clamp(rgb,0,peak_rw) × (white_nits/10000 | /1000), kTransferPQ|HLG)`），
     不再是 `ApplyOetf(rgb/max_val, kTransferSrgb)` 的「显示模拟 + 软膝」。
  2. 新增 `uniform int ootf_enabled` 门控 HLG OOTF：**真编码路径（out_tf≠0）不做 OOTF**
     （导出只做 EOTF，预览必须同式）。同时修掉 GL 原先**无条件**做 OOTF、而 CPU 链按 `st.ootf`
     门控的 **GL/CPU 不一致**。`st.ootf = ... && !st.outTf`。
  3. CPU 回退链同式改写（`oetf(clampRw(x) × wNits/10000, TF_PQ)`），与 GL 逐值对齐。
  4. `video.html` 白点 change 处理器补调 `applyContentControls()`——参考白要进入编码换算，
     否则 `white_nits` uniform 陈旧。徽标文案改为「真编码（与导出同式）」。
  **验证**（Electron + 真实 WebGL2 上下文，非正则猜测）：
  - 着色器 link OK；`white_nits`/`ootf_enabled`/`out_tf`/`disp_peak` 四个 uniform 均存在且 active
  - SDR 源逐灰阶比对 GL 输出 vs 导出公式：**7/7 全部匹配**（tv=0.05→36/36 … tv=1.0→192/192）
  - CPU 回退链 vs 导出公式：**24/24 一致**（跨 peak=500/1000/1250、white=203/400）
  - 切 PQ/HLG 真有差异：tv=0.1 差 31 字节、tv=1.0 差 63 字节（不再是 1–2 字节的伪差异）
  - 参考白在 `gain(=peak/white) × scale(=white/10000)` 中**约掉**（net = peak/10000，与导出一致）
    → 它在这里是**单位换算**，不是额外增益；改 white_nits 而 peak 不变时 PQ 码值不变（已验证）
  ⚠️ 当前 Electron 33 的 Chromium **没有 HDR 画布 API**（`canvas.configureHighDynamicRange`
  不是函数，`dynamic-range: high` 媒体查询为 true）。按用户决定：**始终真 HDR 编码、不做软模拟
  降级**——sRGB 显示器上 PQ/HLG 码值会被按 sRGB 解读而发暗，这是物理限制；HDR 显示器才正确。
  ⚠️ HDR 源（PQ/HLG 源）走同一 `exposure` 且 PAM=clamp(lr,0,1)，导出会大幅压暗（本管线以
  SDR→HDR 为主）；预览按同式对齐，若后续要支持 HDR 源直通需单独设计。

## 视频逐帧 CUDA 真正生效（2026-12：Electron `/video-frame` 接入 FramePump + 输入解读 codec）

- **问题**：`HDRCONV_GPU=1` 时图片走 GPU，但 Electron 视频转换（JS → HTTP `/video-frame`）仍在
  `server.rs` 里逐帧同步调用 CPU `reconstruct_linear_hdr_transform`（8 并发帧 → 8 个核跑满）；
  且 `/status` 恒返回 `method=cpu`。另有两个隐藏门槛：
  (1) Electron 视频页总会下发非空 `inputTransfer`/`inputPrimaries`（SDR 自动 → `hlg` + `709`），
  旧 GPU 内核固定 sRGB/BT.709，`gpu_ok` 直接否决；
  (2) Electron 主进程从未给后端子进程设 `HDRCONV_GPU`。
- **CUDA 新增符号（不改旧 ABI；旧 DLL 缺符号自动回退 CPU）**：
  `hdr_ffi_reconstruct_transform16_rolloff_codec(rgba,w,h,exposure,gamma,r,g,b,peak,rolloff,transfer,matrix9,out)`、
  `hdr_ffi_frame_submit_rolloff_codec(slot,rgba,mode,params,np,transfer,matrix9)`。
  `transfer`: 0=sRGB（含 rec709/rec2020_10/12 同式，对应 `colorspace::eotf` 的 `_` 分支）1=PQ 2=HLG
  3=g22 4=g28 5=lin；`matrix9` = `InputCodec::matrix()`（输入色域→709 行主序，NULL=单位阵）。
  内核 `kFrameTransform16RolloffCodec` 在 `hdr_gpu_ffi.cu`，随后仍走同一 `dToneGain(gamma=1.0)` + 逐通道伽马 + 16-bit 大端。
  **注意**：`image_gamma != 1.0` 时 GPU 内核的 tone_gain 固定 1.0 与 CPU 不同 → `video.rs` 与 server 均要求 `image_gamma≈1` 才走 GPU。
- **Rust**：`gpu.rs` 识别新符号为 optional；`FramePump::try_new` 要求 codec 符号可用；
  新增 `submit_codec(frame_idx,rgba,w,h,params,transfer,Option<&[f64;9]>)`；单帧 `frame_submit`/`frame_wait`
  失败不再让整泵返回 Err，而是记入 `failed`，由 `take_failed()` 读取（CLI `video.rs` 收到即中止并报帧号）。
  `colorspace::InputCodec::{transfer_code,matrix}` 导出 codec。
- **server.rs**：新增进程级 `GpuFrameService`（后台 `gpu-frame-pump` 线程独占 `FramePump`）：
  `spawn_blocking` 的 `/video-frame` 请求把 RGBA+参数提交到服务并等自己的 PAM；服务线程把已入队任务
  批量喂给泵（满槽逐出，3ms 静默后 flush），按帧号回传；单帧 GPU 失败时请求线程重新读帧回退 CPU。
  `/status` 仅在服务真正就绪（feature + DLL codec 符号 + `HDRCONV_GPU=1` + 线程启动成功）时返回
  `method=cuda`，否则如实 `cpu`。`/video-frame` 支持 HLG/PQ/… 任意输入传递函数与输入色域矩阵。
- **Electron**：`main.js` 启动 Rust 后端时默认注入 `HDRCONV_GPU=1`（显式 `HDRCONV_GPU=0` 可强制纯 CPU；
  无 GPU/DLL/未编译 feature 时后端自动回退 CPU，不报错）。
- **实测（本机 RTX 4060 Laptop，1080p 200 帧 nte_bg_input.mp4，编码器 nvenc，输入 HLG+709）**：
  - 同一真实帧 CPU vs GPU `/video-frame`：6,220,800 个 16-bit 样本中仅 990 个差 1 LSB（最大差 1）。
  - `gpu_cpu_parity` 新增 12 组 codec（hlg/pq/g22/g28/lin/srgb × 709/2020/p3/601/470bg/470m/431/22/xyz）：全部 0/41472 字节差。
  - JS 全链路：后端 CPU 时间 **68.5s → 9.7s**（-86%），总耗时 **22.8s → 15.3s**；GPU 帧泵日志
    `[gpu] /video-frame：GPU 帧泵已启用（CUDA 异步管线）`，`/status` 返回 `method=cuda`。
  - ⚠️ 全链路 CPU 仍会被这些**非重建**环节占用（不是本端点回退 CPU）：编码器选 CPU x265/libaom；
    nvenc 产物 coded_height 补边（1080→1088）后 `normalizeCodedHeight` 用 libx265 全核重编码（实测约占 6s）；
    ffmpeg zscale 做线性→BT.2020/PQ 转换及 PNG 拆帧编解码。要彻底降低整机 CPU，需另行 GPU 化最终色彩转换/去补边。
- **后续待办**：PNG 中间落盘（若改为 rawvideo 管道可省 PNG 编解码 CPU）；GPU 编码去补边不用 CPU x265；
  以及把 `image_gamma`（亮度域伽马）也搬进 CUDA `dToneGain` 以取消 `image_gamma≈1` 门槛。

## 待办/未做

- ~~**视频逐帧 GPU 化的剩余缺口**：Electron `/video-frame` 未接入 FramePump~~ → **2026-12 已完成**（见上节）。
- 图片批量转换信号量（`ConversionSemaphore.capacity = 核数/2+1`，8 核=5）：用户提过"加点工作量"，但分析后对 GPU 场景收益有限且有反效果风险，未动
- 返回主页后显示后台转换进度（跨页共享状态）：讨论过，用户暂缓
- PNG 帧落盘（解码中间产物）与 ffmpeg 滤镜/NVENC 补边归一化的 CPU 占用：彻底零 CPU 需把"解码→后端→最终色彩转换→编码"管道化或 GPU 化，改动大，未做

## 已完成（2026-09）

### ST 2094-50 解析 + AV1 Eclipsa（P0-P1，与 hdr-explorer 对照实现）

- **Annex C 全解析器**（`backend/rust/src/st2094_50.rs`）：BitReader + `AgtmMetadata/Altr/ComponentMix/Point2`，
  支持 C.3.8 参考白配方自动合成（2 ALTR / 8 控制点）与通用分支（1–4 ALTR / ≤32 控制点 /
  component mixing 0-3 / 色域模式 0-3 / PCHIP 或 θ→tan 斜率）。位级对齐 hdr-explorer `agtm_parser.ts`。
- **码流提取**（`backend/rust/src/hdr_meta.rs`）：AV1 OBU（metadata type=5 + ITUT_T35）扫描、IVF 解析、
  HEVC Annex B SEI（type 39/40 + payload_type 4）扫描、去重聚合。
- **`hdrconv read-hdr-meta`**：ffprobe 读 mdcv/clli/CICP + ffmpeg 提取裸流 → 2094-50 JSON。
  端到端验证：实验 Eclipsa 视频读出 3 窗 baseline 14691/13763/13233（×10000）与文档记录完全一致。
- **AV1 注入**（`eclipsa.rs attach_eclipsa_av1` + `hdr_meta::inject_t35_into_ivf`）：
  MP4 → IVF → 逐帧插 metadata OBU → remux MP4。`attach_eclipsa` 自动 ffprobe 探测 codec 分流
  （HEVC → SEI 注入；AV1 → OBU 注入），`video_converter.js`/前端 AV1+Eclipsa 限制已放开。
- **⚠️ AV1 注入位置实验结论（重要踩坑）**：
  - leading（metadata 在 frame OBU 前，无 TD）：gyan libaom 3.14 软件解码崩溃（-1145393733）
  - TD+leading（补 temporal delimiter）：**NVDEC 也崩**——MP4/IVF 的 AV1 sample 规范上不含 TD
    （ISO/IEC 23008-30），硬件解码头不接受
  - **trailing（帧尾）**：NVDEC 完整解码 ✓；gyan libaom 3.14 对 ITUT_T35 metadata OBU 软件解调
    仍有 -1145393733 缺陷（与既有 MEMORY 记录一致，项目解码策略 NVDEC 优先可绕开）
  - 字节合法性已验证（`2a 0b 04 b5 00 90 00 01 00 40 xx xx 80`），`read-hdr-meta` 可完整读回。
- **验收**：AV1 HDR10 → attach → NVDEC 全解 198 帧 ✓ + read-hdr-meta 3 窗 ✓ + bt2020/smpte2084 色彩保留 ✓。

### 杂项
- `.vscode/launch.json` 新增 Electron 调试（主进程 node + 渲染进程 chrome attach，`--remote-debugging-port=9222`）。
- 修复 `ultra_hdr.rs` doctest 编译失败（高斯核代码块标注 `text`），恢复 `cargo test` 全绿。

## Git 提交习惯

- 本机 git 需注入 safe.directory（仓库被 BUILTIN\Administrators 拥有）：
  ```powershell
  $env:GIT_CONFIG_COUNT="1"; $env:GIT_CONFIG_KEY_0="safe.directory"; $env:GIT_CONFIG_VALUE_0="C:/Users/Administrator/Documents/Java/hdr_electron"
  ```
- 提交说明用**中文**，格式 `类型: 摘要`（fix/perf/log/docs）
