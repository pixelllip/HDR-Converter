// 验证视频预览（WebGL2 主链）的亮度域伽马 imageGamma 与导出一致：
// 同一中灰 SDR 帧，imageGamma<1 提亮中调、>1 压暗中调（只作用于 B 曲线内 y^γ）。
// 用法：node_modules\electron\dist\electron.exe tests\verify_video_image_gamma_preview.js
const { app, BrowserWindow } = require('electron')
const path = require('path')
const fs = require('fs')
const { spawnSync } = require('child_process')
const systemTheme = require('../system_theme')

const FFMPEG = path.join(__dirname, '..', 'backend', 'ffmpeg', 'ffmpeg.exe')
const ROOT = path.join(__dirname, '..')
const TMP = path.join(__dirname, 'tmp_video_rolloff')
const FRAME_MP4 = path.join(TMP, 'midgray_preview.mp4')
let failed = false
function check(ok, label, detail) { console.log((ok ? '✅ ' : '❌ ') + label + (detail ? ' — ' + detail : '')); if (!ok) failed = true }
fs.mkdirSync(TMP, { recursive: true })
if (!fs.existsSync(FRAME_MP4)) {
  const r = spawnSync(FFMPEG, ['-y', '-v', 'error', '-f', 'lavfi', '-i', 'color=c=0x808080:size=64x64:rate=10', '-t', '1', '-pix_fmt', 'yuv420p', FRAME_MP4], { windowsHide: true })
  if (r.status !== 0) { console.error('❌ 生成测试视频失败'); process.exit(1) }
}
const guard = setTimeout(() => { console.error('❌ 超时'); app.exit(1) }, 60000)
app.whenReady().then(async () => {
  systemTheme.registerSystemTheme()
  const win = new BrowserWindow({ show: false, width: 900, height: 700, webPreferences: { preload: path.join(ROOT, 'preload.js'), contextIsolation: true, nodeIntegration: false, webSecurity: false } })
  await win.loadFile(path.join(ROOT, 'views', 'video.html'))
  await new Promise((r) => setTimeout(r, 1200))
  const src = 'file:///' + FRAME_MP4.replace(/\\/g, '/').replace(/^\//, '')
  const init = await win.webContents.executeJavaScript(`(async () => {
    const cv = document.createElement('canvas'); cv.id = 'hdrRenderCvGamma'; cv.width = 64; cv.height = 64; document.body.appendChild(cv)
    const badge = document.createElement('span'); document.body.appendChild(badge)
    window.__gammaPreview = { cv, badge }
    window.HdrPreviewMedia.init({ renderCanvas: cv, badgeEl: badge })
    window.HdrPreviewMedia.loadMedia(${JSON.stringify(src)})
    return new Promise((resolve) => setTimeout(() => resolve({ hasMedia: !!window.HdrPreviewMedia, badge: badge.textContent }), 1200))
  })()`)
  check(!!init.hasMedia, '预览模块已加载')
  check(!/CPU/.test(init.badge), 'HDR 预览走 WebGL2（未回退 CPU）', init.badge)
  const readPixel = async (imageGamma) => win.webContents.executeJavaScript(`(async () => {
    window.HdrPreviewMedia.applyContent({
      tf: 'srgb', gamut: '709', dispPeak: 500, outTf: null,
      sdrGain: 500 / 203, whiteNits: 203, peakNits: 500,
      rolloff: 0.45, imageGamma: ${imageGamma}, isHdr: false
    })
    await new Promise((r) => setTimeout(r, 450))
    window.HdrPreviewMedia.refreshFrame()
    await new Promise((r) => setTimeout(r, 250))
    const { cv } = window.__gammaPreview
    const gl = cv.getContext('webgl2')
    const px = new Uint8Array(4)
    gl.readPixels((cv.width / 2) | 0, (cv.height / 2) | 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, px)
    return [px[0], px[1], px[2]]
  })()`)
  const p08 = await readPixel(0.8)
  const p10 = await readPixel(1.0)
  const p12 = await readPixel(1.2)
  const lum = (p) => 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2]
  console.log(`imageGamma=0.8 中灰 RGB=${p08} lum=${lum(p08).toFixed(1)}`)
  console.log(`imageGamma=1.0 中灰 RGB=${p10} lum=${lum(p10).toFixed(1)}`)
  console.log(`imageGamma=1.2 中灰 RGB=${p12} lum=${lum(p12).toFixed(1)}`)
  check(lum(p08) > lum(p10) + 4, 'imageGamma=0.8 提亮中调')
  check(lum(p12) < lum(p10) - 4, 'imageGamma=1.2 压暗中调')
  check(Math.abs(p10[0] - p10[1]) < 2 && Math.abs(p10[1] - p10[2]) < 2, '中灰三通道一致（亮度域伽马不改色度）')
  clearTimeout(guard)
  app.exit(failed ? 1 : 0)
}).catch((e) => { console.error('❌', e); clearTimeout(guard); app.exit(1) })
