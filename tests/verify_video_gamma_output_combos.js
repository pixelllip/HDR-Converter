// 验证视频侧四种输出组合（HDR10/Eclipsa Video × PQ/HLG）的伽马语义一致：
//   - 传递函数下拉只决定输出编码曲线；输入解读始终跟随源（SDR/未标 → HLG）。
//   - 同一 SDR 中灰源，在 HDR10+PQ、HDR10+HLG、Eclipsa+PQ、Eclipsa+HLG 下：
//       imageGamma=0.8 提亮中调、1.2 压暗中调，且四种组合渲染结果逐值一致；
//       resolveVideoSignalSelection() 的输入解读均为 hlg，仅输出曲线不同。
//   - HDR10+PQ 不再把 SDR 码值按 PQ 解码（修复 gamma 语义与其余三组合不同）。
//
// 用法：node_modules\electron\dist\electron.exe tests\verify_video_gamma_output_combos.js
const { app, BrowserWindow, ipcMain } = require('electron')
const path = require('path')
const fs = require('fs')
const { spawnSync } = require('child_process')
const systemTheme = require('../system_theme')

const FFMPEG = path.join(__dirname, '..', 'backend', 'ffmpeg', 'ffmpeg.exe')
const ROOT = path.join(__dirname, '..')
const TMP = path.join(__dirname, 'tmp_video_rolloff')
const FRAME_MP4 = path.join(TMP, 'midgray_preview.mp4')
let failed = false
function check(ok, label, detail) {
  console.log((ok ? '✅ ' : '❌ ') + label + (detail ? ' — ' + detail : ''))
  if (!ok) failed = true
}
fs.mkdirSync(TMP, { recursive: true })
if (!fs.existsSync(FRAME_MP4)) {
  const r = spawnSync(FFMPEG, ['-y', '-v', 'error', '-f', 'lavfi', '-i', 'color=c=0x808080:size=64x64:rate=10', '-t', '1', '-pix_fmt', 'yuv420p', FRAME_MP4], { windowsHide: true })
  if (r.status !== 0) { console.error('❌ 生成测试视频失败'); process.exit(1) }
}
const guard = setTimeout(() => { console.error('❌ 超时'); app.exit(1) }, 90000)
const exportPayloads = []
ipcMain.handle('get-backend-status', () => null)
ipcMain.handle('convert-video', (_event, payload) => {
  exportPayloads.push(payload)
  return { canceled: true } // 只验证点击转换时提交的参数；不真正启动编码
})
app.whenReady().then(async () => {
  systemTheme.registerSystemTheme()
  const win = new BrowserWindow({ show: false, width: 1100, height: 900, webPreferences: { preload: path.join(ROOT, 'preload.js'), contextIsolation: true, nodeIntegration: false, webSecurity: false } })
  await win.loadFile(path.join(ROOT, 'views', 'video.html'))
  await new Promise((r) => setTimeout(r, 1000))
  const src = 'file:///' + FRAME_MP4.replace(/\\/g, '/').replace(/^\//, '')
  const init = await win.webContents.executeJavaScript(`(async () => {
    applyAutoInputSignal({ colorTransfer: '', colorPrimaries: 'bt709' })
    const sig = resolveVideoSignalSelection()
    const label = document.querySelector('label[for="videoInputTransfer"]').textContent
    const hasWarn = !!document.getElementById('vSdrPqWarn')
    // 在 drawElements 同一 JS 任务内回读，避免 WebGL 绘制缓冲在合成后被清空导致偶发 0。
    const glProto = WebGL2RenderingContext.prototype
    const origDrawElements = glProto.drawElements
    glProto.drawElements = function (...args) {
      const r = origDrawElements.apply(this, args)
      try {
        const px = new Uint8Array(4)
        this.readPixels((this.drawingBufferWidth / 2) | 0, (this.drawingBufferHeight / 2) | 0, 1, 1, this.RGBA, this.UNSIGNED_BYTE, px)
        window.__lastGlPx = [px[0], px[1], px[2]]
      } catch (e) { window.__lastGlPx = ['err', String(e)] }
      return r
    }
    const cv = document.createElement('canvas')
    cv.id = 'hdrRenderCvCombos'
    cv.width = 64
    cv.height = 64
    document.body.appendChild(cv)
    const badge = document.createElement('span')
    document.body.appendChild(badge)
    window.__comboPreview = { cv, badge }
    window.HdrPreviewMedia.init({ renderCanvas: cv, badgeEl: badge })
    window.HdrPreviewMedia.loadMedia(${JSON.stringify(src)})
    await new Promise((r) => setTimeout(r, 1200))
    return { sig, label, hasWarn, badge: badge.textContent }
  })()`)
  check(init.sig.tf === 'hlg' && init.sig.outTf === 'hlg' && init.sig.isEclipsa === false, '默认 auto：输入解读 HLG、输出跟随源 HLG', JSON.stringify(init.sig))
  check(/输出编码/.test(init.label) && !/输入解读 \+ 输出编码/.test(init.label), '传递函数下拉标签明确为输出编码曲线', init.label)
  check(!init.hasWarn, '移除“SDR+PQ 会发暗”的过时警告（PQ 输出不再改写输入解读）')
  check(!/CPU/.test(init.badge), 'HDR 预览走 WebGL2（未回退 CPU）', init.badge)

  const readCombo = async (format, curve, gamma) => win.webContents.executeJavaScript(`(async () => {
    const fmt = ${JSON.stringify(format)}, curve = ${JSON.stringify(curve)}, gamma = ${Number(gamma)}
    const f = document.getElementById('videoFormatSelect')
    const sel = document.getElementById('videoInputTransfer')
    // 先回到 HDR10（若先前在 Eclipsa，会恢复锁定前选项），再按用户操作设输出曲线/格式。
    f.value = 'hdr10'
    f.dispatchEvent(new Event('change', { bubbles: true }))
    sel.value = curve
    sel.dispatchEvent(new Event('change', { bubbles: true }))
    if (fmt === 'eclipsa') {
      f.value = 'eclipsa'
      f.dispatchEvent(new Event('change', { bubbles: true }))
    }
    const g = document.getElementById('videoImageGamma')
    g.value = String(gamma)
    g.dispatchEvent(new Event('input', { bubbles: true }))
    const sig = resolveVideoSignalSelection()
    await new Promise((r) => setTimeout(r, 300))
    window.HdrPreviewMedia.refreshFrame()
    await new Promise((r) => setTimeout(r, 220))
    return { px: window.__lastGlPx, sig, info: document.getElementById('videoHdrInfo').textContent, badge: window.__comboPreview.badge.textContent }
  })()`)

  const combos = [
    ['hdr10', 'hlg', false],
    ['hdr10', 'pq', false],
    ['eclipsa', 'pq', true],
    ['eclipsa', 'hlg', true],
  ]
  const results = {}
  for (const [format, curve, isEclipsa] of combos) {
    const name = format + '+' + curve
    const r = {}
    for (const gamma of [0.8, 1.0, 1.2]) r[gamma] = await readCombo(format, curve, gamma)
    results[name] = r
    const s = r[1.0].sig
    check(s.tf === 'hlg' && s.outTf === curve && s.isEclipsa === isEclipsa,
      `${name}：输入解读固定 HLG，输出曲线=${curve.toUpperCase()}，格式 Eclipsa=${isEclipsa}`,
      JSON.stringify(s))
    const lum = (p) => 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2]
    const [p08, p10, p12] = [r[0.8].px, r[1.0].px, r[1.2].px]
    check(Array.isArray(p10) && p10.every((v) => typeof v === 'number'), `${name}：读取到有效中灰像素`, JSON.stringify({ p08, p10, p12 }))
    check(lum(p08) > lum(p10) + 4 && lum(p12) < lum(p10) - 4,
      `${name}：伽马 0.8 提亮中调、1.2 压暗中调`, `0.8→${lum(p08).toFixed(1)} / 1.0→${lum(p10).toFixed(1)} / 1.2→${lum(p12).toFixed(1)}`)
  }
  // 四种组合在三个伽马下的预览像素应逐值一致（允许 ±1 的 WebGL 量化抖动）
  const base = results['hdr10+pq']
  for (const name of ['hdr10+hlg', 'eclipsa+pq', 'eclipsa+hlg']) {
    for (const gamma of [0.8, 1.0, 1.2]) {
      const a = base[gamma].px
      const b = results[name][gamma].px
      const maxDiff = Math.max(...a.map((v, i) => Math.abs(v - b[i])))
      check(maxDiff <= 1, `${name} 与 hdr10+pq 在 γ=${gamma} 下预览一致（差 ≤1）`, `${JSON.stringify(a)} vs ${JSON.stringify(b)}`)
    }
  }

  // HDR10+PQ 不再把 SDR 码值当 PQ 解码：gamma=1.0 时应与 HLG 输出同亮（90 灰阶而非 24）。
  const hdr10PqGray = results['hdr10+pq'][1.0].px[0]
  check(hdr10PqGray > 80, 'HDR10+PQ 对 SDR 源仍按 HLG 解码（中灰不落入 PQ 暗场）', `gray=${hdr10PqGray}`)

  // 导出提交给主进程的 settings：四种组合的 inputTransfer 必须同为源解读 HLG，
  // 只有 outputTransfer 随所选曲线变化；imageGamma 必须同值。
  const doExportClick = async (format, curve, gamma) => win.webContents.executeJavaScript(`(async () => {
    const fmt = ${JSON.stringify(format)}, curve = ${JSON.stringify(curve)}, gamma = ${Number(gamma)}
    const f = document.getElementById('videoFormatSelect')
    const sel = document.getElementById('videoInputTransfer')
    f.value = 'hdr10'; f.dispatchEvent(new Event('change', { bubbles: true }))
    sel.value = curve; sel.dispatchEvent(new Event('change', { bubbles: true }))
    if (fmt === 'eclipsa') { f.value = 'eclipsa'; f.dispatchEvent(new Event('change', { bubbles: true })) }
    const g = document.getElementById('videoImageGamma')
    g.value = String(gamma); g.dispatchEvent(new Event('input', { bubbles: true }))
    currentVideoPath = 'C:\\\\tmp\\\\fake_sdr_input.mp4'
    document.getElementById('videoOutputPath').value = 'C:\\\\tmp\\\\fake_output.mp4'
    const btn = document.getElementById('btnConvertVideo')
    btn.disabled = false
    btn.click()
    await new Promise((r) => setTimeout(r, 120))
    return true
  })()`)
  for (const [format, curve] of combos) {
    const before = exportPayloads.length
    await doExportClick(format, curve, 0.8)
    const p = exportPayloads[before]
    const s = p && p.settings
    check(!!s && s.inputTransfer === 'hlg' && s.outputTransfer === curve && s.imageGamma === 0.8 && s.gamma === 1.0,
      `导出 ${format}+${curve}：inputTransfer=hlg、outputTransfer=${curve}、imageGamma=0.8、gamma=1.0`,
      JSON.stringify(s && { inputTransfer: s.inputTransfer, outputTransfer: s.outputTransfer, imageGamma: s.imageGamma, gamma: s.gamma }))
  }

  // 真 HDR 源：输入解读跟随 ffprobe（PQ），输出曲线仍可由下拉单独选择。
  const hdrSel = await win.webContents.executeJavaScript(`(() => {
    applyAutoInputSignal({ colorTransfer: 'smpte2084', colorPrimaries: 'bt2020' })
    const $ = (id) => document.getElementById(id)
    const f = $('videoFormatSelect'), sel = $('videoInputTransfer')
    const out = []
    f.value = 'hdr10'; f.dispatchEvent(new Event('change', { bubbles: true }))
    for (const curve of ['hlg', 'pq']) {
      sel.value = curve; sel.dispatchEvent(new Event('change', { bubbles: true }))
      out.push({ fmt: 'hdr10', curve, sig: resolveVideoSignalSelection() })
    }
    f.value = 'eclipsa'; f.dispatchEvent(new Event('change', { bubbles: true }))
    for (const curve of ['pq', 'hlg']) {
      sel.value = curve; sel.dispatchEvent(new Event('change', { bubbles: true }))
      out.push({ fmt: 'eclipsa', curve, sig: resolveVideoSignalSelection() })
    }
    return out
  })()`)
  for (const x of hdrSel) {
    check(x.sig.tf === 'pq' && x.sig.outTf === x.curve && x.sig.isEclipsa === (x.fmt === 'eclipsa'),
      `HDR PQ 源 ${x.fmt}+${x.curve}：输入解读 PQ，输出曲线 ${x.curve.toUpperCase()}`, JSON.stringify(x.sig))
  }
  clearTimeout(guard)
  app.exit(failed ? 1 : 0)
}).catch((e) => { console.error('❌', e); clearTimeout(guard); app.exit(1) })
