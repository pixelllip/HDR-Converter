# HDR Converter 发行版变动总结（2026-12-17）

当前版本：**0.4.4**  
汇总范围：`3bb0397..HEAD`（本地 `main`，共 6 个提交）  
重点：图片/视频亮度控制对齐、视频亮度域伽马、HDR10+PQ 伽马语义修复、视频链 CUDA 帧泵、版本号升至 0.4.4。

---

## 一、图片侧：亮度控制双模式

- 图片页新增「亮度模式」分段按钮，两种模式并存、可连续切换：
  - **亮度滚降**：沿用 `rolloff` 0–1（默认 0.45），并实时显示实际基带全局亮度  
    `G = 参考白 + (峰值 − 参考白) × rolloff`。
  - **直接全局亮度**：直接填写目标尼特 `G ∈ [参考白, 峰值]`，内部反解为等效 `r_eff = (G − 参考白)/(峰值 − 参考白)`。
- 模式切换按当前实际亮度连续换算；峰值/参考白变化时，直接模式保持绝对尼特并按范围钳制，滚降模式保持系数并刷新实际亮度读数。
- **核心算法未改**：B 曲线、`tone_exposure` 的 `y_max` 峰值锚定、Ultra HDR 局部高光与增益图量化均保持原样；`globalBrightnessNits` 只在入口反解成原 `rolloff` 参数。
- CLI 新增图片参数 `--global-brightness <nit>`。
- 图片 GPU 入口只增加同一参数换算，CUDA 内核与 DLL 行为不变。

## 二、视频侧：亮度双模式与亮度域伽马

- 视频页同步提供「亮度滚降 / 直接全局亮度」双模式，统一归一到有效 `r_eff`；该值同时喂给：
  - 导出基带重建 `/video-frame`
  - `analyze-eclipsa` 窗口预分析
  - 实时预览 `HdrPreviewMedia`
  - AGTM 预分析缓存键
- 视频页补齐「伽马（中调明暗）」`imageGamma`（0.1–2，默认 1.0）：
  - 与图片侧同式：在亮度 B 曲线内先做 `y^γ`，只改亮度、不改色度；白端由亮度模式控制。
  - 与旧逐通道 `gamma` 分离；视频 UI 的逐通道 `gamma` 仍固定 1.0，`imageGamma=1.0` 时输出与原行为逐值一致。
  - 全链路贯通：页面 → `video_converter.js`（`/video-frame` 的 `imageGamma`）→ Rust `reconstruct_linear_hdr_transform`；`analyze-eclipsa --image-gamma` → Eclipsa SDR 预分析；预览 GLSL/CPU 同步；`gamma≠1` 时视频 GPU 路径按既有约定回退 CPU。
- 视频页新增/补齐真实 WebGL2 预览与亮度、伽马链路回归测试。

## 三、修复：HDR10 + PQ 的伽马语义与其他三种组合不一致

- **问题根因**：HDR10 模式下旧「传递函数」下拉同时充当输入解读与输出编码。SDR 源选择 HDR10+PQ 时，SDR 码值被按 PQ 码解码，亮度 B 曲线与亮度域伽马作用在 PQ 暗场线性光上；而 HDR10+HLG、Eclipsa+PQ、Eclipsa+HLG 的输入解读均跟随实际源（SDR/未标默认 HLG）。
- **修复方案**：输入解读与输出编码曲线彻底分家，HDR10 与 Eclipsa 统一语义：
  - 输入解读始终跟随源：ffprobe 探测的 PQ/HLG；SDR 或未标源默认 HLG。
  - 「传递函数」下拉改为「**输出编码曲线**」：只决定 HDR10 输出传函或 Eclipsa 基带传函；`auto` 跟随源传函，`pq`/`hlg` 为显式输出曲线（Eclipsa 下仍锁定 PQ/HLG 两选一）。
  - 预览 `applyContentControls()` 与导出 `doConvertVideo()` 共用 `resolveVideoSignalSelection()`，避免两套解析再次漂移。
- **效果**：同一 SDR 中灰源在四种组合（HDR10/Eclipsa × PQ/HLG）下，`imageGamma=0.8/1.0/1.2` 的预览灰阶均为 `126 / 90 / 67`，逐值一致；导出 `inputTransfer` 均为源解读 HLG，仅 `outputTransfer` 随所选曲线变化。
- 移除已不成立的「SDR + PQ 会发暗」提示；UI 上明确区分「输入解读」与「输出编码」。

## 四、CUDA 与视频逐帧性能

- Electron `/video-frame` 接入统一异步 **GPU FramePump**（pinned 双缓冲 + 多槽 stream），与 `hdrconv video` CLI 共用帧泵；此前 Electron 请求逐帧同步跑 CPU。
- CUDA 新增视频输入解读 codec 内核与入口：
  - 支持输入传递函数：PQ / HLG / g22 / g28 / lin / sRGB（含 rec709、rec2020_10/12 同式）。
  - 支持输入色域 → BT.709 的 3×3 矩阵，覆盖 GUI 的 HLG/PQ 输入与 11 种色域。
  - 旧 DLL 缺少新符号时视频 GPU 入口整体回退 CPU，不会误用旧签名。
- 后端默认行为：
  - Electron 主进程启动 Rust 后端时默认 `HDRCONV_GPU=1`，无 GPU / 无 DLL / 未编译 GPU feature 时自动回退 CPU；设置 `HDRCONV_GPU=0` 可强制纯 CPU。
  - `/status` 仅在实际 GPU 帧泵就绪时上报 `method=cuda`，否则如实上报 `cpu`。
  - 单帧 GPU 提交/等待失败会记录原因并回退 CPU / 中止整段转换，不再静默丢帧。
- `analyze-eclipsa` 仍沿用独立后处理路径；视频页 Eclipsa 元数据与 GPU 帧泵解耦。

## 五、测试、工程与文档

- 新增/更新测试：
  - `tests/verify_image_global_brightness.js`、`tests/verify_image_brightness_modes_ui.js`
  - `tests/verify_video_brightness_modes_ui.js`、`tests/verify_video_image_gamma_preview.js`
  - `tests/verify_video_gamma_output_combos.js`（四组合预览 + 导出参数 + HDR PQ 源）
  - Rust `video_reconstruct_uses_image_gamma_on_midtones` 与 GPU/CPU parity codec 用例
- 清理 `tests/video_frames/` 下 15 个已提交的历史 PNG 测试产物，减小仓库体积。
- 同步更新 `README.md`、`MEMORY.md`、`types/ipc.d.ts` 与 `views/video.html` 文案/注释。

## 六、兼容性与行为变化提示

- **HDR10 + PQ**：现在表示「按源实际传函解码，再以 PQ 输出」，不再把 SDR 源当 PQ 码解码；SDR 源选 PQ 输出不会再异常发暗。若旧工作流依赖“显式按 PQ 解读 SDR 码值”，新行为会不同。
- **默认值不变**：`imageGamma=1.0`、`rolloff=0.45`、`gamma=1.0`、`rgb=1:1:1` 时，亮度/伽马默认输出与原行为逐值一致。
- **Eclipsa**：基带仍锁定 PQ / HLG 两选一，输入解读仍跟随源；仅与 HDR10 统一了输入/输出分离语义。
- **GPU 默认开启**：Electron 启动后端默认设置 `HDRCONV_GPU=1`；需要纯 CPU 对比或排障时设 `HDRCONV_GPU=0`。CLI 仍需显式设置 `HDRCONV_GPU=1`。

## 七、本次验证记录

- Rust：`cargo test` → 19 + 31 passed，2 ignored（基准/需生成对照文件），0 failed。
- CUDA/CPU parity：`HDRCONV_GPU=1 cargo test --features gpu --test regression -- --ignored gpu_cpu_parity --nocapture` → 通过；视频 transform16 及 12 组输入传递函数/色域 codec 用例均 **0 字节差**。
- Electron/WebGL2：
  - `tests/verify_video_gamma_output_combos.js` → 全部通过（四组合 γ=0.8/1.0/1.2 灰阶 126/90/67 一致）。
  - `tests/verify_video_image_gamma_preview.js` → 通过。
  - `tests/verify_video_brightness_modes_ui.js` → 通过。
- 静态/契约检查：
  - `node tests/check_inline_syntax.js` → 3 个页面内联脚本与所引用 ID 全部通过。
  - `node tests/check_types.js` → 通过。
- 说明：本地被 `.gitignore` 忽略的旧基准文件 `backend/rust/tests/tmp_bench_gpu.rs` 仍使用过时函数签名，未纳入本次提交；运行 `cargo test --features gpu` 时建议先移除/更新该本地文件，或使用上面的 `--test regression` 过滤方式。
