'use strict'
/**
 * 验证图片侧「全局亮度（尼特）」（2026-11）
 *
 * 语义：globalBrightnessNits = G（尼特，范围 [参考白, 峰值]）= 旧 rolloff 的绝对亮度写法；
 *       只换参数单位：r = (G-参考白)/(峰值-参考白)。
 *       m = tone_exposure(峰值/白点, y_max) 仍由原 B 曲线算法决定（不重写曲线/锚点/局部高光）。
 *       纯白图 y_max=1 → m=峰值/参考白，tone_target 白端 = 1+(m-1)r = G/参考白，所以白点尼特 ≈ G。
 *
 * 断言（走真实 Rust hdrconv serve，经 /preview 与 /convert）：
 *   1. 纯白图全局亮度 G=203/225/500 → 预览 PQ 反解尼特 ≈ G（仅因 y_max=1 时白端恰落 G）；
 *   2. /convert jpg_icc 的首像素与预览同式同值；
 *   3. G<参考白钳到参考白；G>峰值钳到峰值；
 *   4. Ultra HDR 全白图的 maxBoost 同样随等效 rolloff 变化，白端 ≈ G。
 *
 * 用法：node tests/verify_image_global_brightness.js
 */
const fs = require('fs')
const path = require('path')
const http = require('http')
const { spawn } = require('child_process')
const { detectAndExtractGainMap } = require('./hdr-gainmap')

const FFMPEG = path.join(__dirname, '..', 'backend', 'ffmpeg', 'ffmpeg.exe')
const HDRCONV = path.join(__dirname, '..', 'backend', 'rust', 'target', 'release', 'hdrconv.exe')
const PORT = 18821
const TMP = path.join(__dirname, 'tmp_image_global_brightness')
const WHITE = path.join(TMP, 'white.png')
const WHITE_N = 203
const PEAK_N = 1000

function runRaw(exe, args) {
  return new Promise((resolve, reject) => {
    const p = spawn(exe, args, { stdio: 'ignore', windowsHide: true })
    p.on('error', reject)
    p.on('close', (code) => (code === 0 ? resolve() : reject(new Error(`exit=${code}`))))
  })
}

function httpBin(method, route, body) {
  return new Promise((resolve, reject) => {
    const payload = body ? Buffer.from(JSON.stringify(body)) : null
    const req = http.request({
      host: '127.0.0.1', port: PORT, path: route, method,
      headers: payload ? { 'Content-Type': 'application/json', 'Content-Length': payload.length } : {},
    }, (res) => {
      const chunks = []
      res.on('data', (c) => chunks.push(c))
      res.on('end', () => resolve(Buffer.concat(chunks)))
    })
    req.on('error', reject)
    if (payload) req.write(payload)
    req.end()
  })
}

async function waitHealth(timeoutMs = 20000) {
  const deadline = Date.now() + timeoutMs
  let last
  while (Date.now() < deadline) {
    try {
      const b = await httpBin('GET', '/health')
      if (b.toString().includes('ok')) return
    } catch (e) { last = e }
    await new Promise((r) => setTimeout(r, 200))
  }
  throw last || new Error('后端就绪超时')
}

/** PQ EOTF：码值 0..1 → 尼特（与后端 st2094_50::pq_eotf 同式） */
function pqEotf(v) {
  const m = 78.84375, n = 0.1593017578125, c1 = 0.8359375, c2 = 18.8515625, c3 = 18.6875
  const y = Math.pow(Math.max(0, Math.min(1, v)), 1 / m)
  return Math.pow(Math.max(0, y - c1) / (c2 - c3 * y), 1 / n) * 10000
}

function decodeFirstPixel(buf) {
  return new Promise((resolve, reject) => {
    const p = spawn(FFMPEG, ['-v', 'error', '-i', 'pipe:0', '-frames:v', '1', '-f', 'rawvideo', '-pix_fmt', 'rgb24', '-'],
      { stdio: ['pipe', 'pipe', 'ignore'], windowsHide: true })
    const chunks = []
    p.stdout.on('data', (d) => chunks.push(d))
    p.on('error', reject)
    p.on('close', () => resolve(Buffer.concat(chunks)))
    p.stdin.end(buf)
  })
}

function baseSettings(extra = {}) {
  return {
    outputFormat: 'jpg_icc', outputGamut: '2020', quality: 1,
    whiteNits: WHITE_N, peakNits: PEAK_N, imageGamma: 1,
    globalBrightnessNits: 225,
    ...extra,
  }
}

async function previewNits(settings) {
  const raw = await httpBin('POST', '/preview', { inputPath: WHITE, settings })
  let j
  try { j = JSON.parse(raw.toString()) } catch (e) { throw new Error('preview 响应非 JSON: ' + raw.toString().slice(0, 160)) }
  if (!j.dataUrl) throw new Error('preview 无 dataUrl: ' + JSON.stringify(j).slice(0, 160))
  const px = await decodeFirstPixel(Buffer.from(j.dataUrl.split(',')[1], 'base64'))
  return pqEotf(px[0] / 255)
}

function maxBoostFromUhdr(jpegPath) {
  const r = detectAndExtractGainMap(fs.readFileSync(jpegPath), '.jpg')
  if (!r || !r.hasGainMap) throw new Error('Ultra HDR 输出无增益图')
  return Math.pow(2, r.metadata.gainMapMaxLog2)
}

async function main() {
  if (!fs.existsSync(HDRCONV)) throw new Error('未找到 release hdrconv.exe，请先 cargo build --release')
  if (!fs.existsSync(FFMPEG)) throw new Error('未找到 ffmpeg.exe')
  fs.mkdirSync(TMP, { recursive: true })
  await runRaw(FFMPEG, ['-y', '-v', 'error', '-f', 'lavfi', '-i', 'color=c=0xffffff:size=64x64:rate=1',
    '-frames:v', '1', '-pix_fmt', 'rgb24', WHITE])

  console.log('启动 Rust 后端 serve…')
  const server = spawn(HDRCONV, ['serve', '--port', String(PORT)], { windowsHide: true, stdio: 'ignore' })
  let ok = true
  try {
    await waitHealth()
    const at = (cond, msg) => { console.log(`${cond ? '✅' : '❌'} ${msg}`); if (!cond) ok = false }

    // 1) 预览：直接全局亮度模式 G = 203 / 225 / 500；纯白图 y_max=1 → 白点尼特 ≈ G
    for (const g of [203, 225, 500]) {
      const nits = await previewNits(baseSettings({ globalBrightnessNits: g }))
      at(Math.abs(nits - g) < Math.max(3, g * 0.035), `预览 G=${g} → 白点 ${nits.toFixed(1)} nit`)
    }
    // 1b) 亮度滚降模式仍走原参数：r=0.45、峰值1000 → 实际全局亮度=203+(1000-203)×0.45=561.65 nit
    const rollSettings = baseSettings({ rolloff: 0.45 })
    delete rollSettings.globalBrightnessNits
    const rollNits = await previewNits(rollSettings)
    at(Math.abs(rollNits - 561.65) < 14, `滚降模式 r=0.45/峰值1000 → 白点 ${rollNits.toFixed(1)} nit（实际全局亮度应≈561.7）`)

    // 2) 导出 jpg_icc 与预览同式：白点同样 ≈ G
    const outIcc = path.join(TMP, 'g225.jpg')
    const cr = JSON.parse((await httpBin('POST', '/convert', {
      inputPath: WHITE, outputPath: outIcc, settings: baseSettings({ globalBrightnessNits: 225 }),
    })).toString())
    if (!cr.success) throw new Error('jpg_icc 导出失败: ' + cr.message)
    const iccPx = await decodeFirstPixel(fs.readFileSync(outIcc))
    const iccNits = pqEotf(iccPx[0] / 255)
    at(Math.abs(iccNits - 225) < 8, `导出 jpg_icc G=225 → 白点 ${iccNits.toFixed(1)} nit（应≈225）`)

    // 3) 越界钳制：G<参考白 → 203；G>峰值 → 峰值
    const lo = await previewNits(baseSettings({ peakNits: 500, globalBrightnessNits: 150 }))
    at(Math.abs(lo - 203) < 7, `G=150 < 参考白 → 钳到 203，实际 ${lo.toFixed(1)} nit`)
    const hi = await previewNits(baseSettings({ peakNits: 500, globalBrightnessNits: 900 }))
    at(Math.abs(hi - 500) < 15, `G=900 > 峰值 500 → 钳到 500，实际 ${hi.toFixed(1)} nit`)

    // 4) Ultra HDR：全白图无局部镜面高光 → maxBoost 由 G 定（G=225 与 G=500 应明显不同）
    const boosts = {}
    for (const g of [225, 500]) {
      const out = path.join(TMP, `g${g}.jpg`)
      const r = JSON.parse((await httpBin('POST', '/convert', {
        inputPath: WHITE, outputPath: out, settings: baseSettings({ outputFormat: 'jpg', globalBrightnessNits: g }),
      })).toString())
      if (!r.success) throw new Error('Ultra HDR 导出失败: ' + r.message)
      boosts[g] = maxBoostFromUhdr(out)
      const want = (g / WHITE_N + 1 / 64) / (1 + 1 / 64)
      at(Math.abs(boosts[g] - want) < 0.02, `Ultra HDR G=${g} → maxBoost ${boosts[g].toFixed(3)}（期望 ${want.toFixed(3)}）`)
    }
    at(boosts[500] > boosts[225] + 0.5, 'Ultra HDR 全局亮度增大 → 等效 rolloff 增大 → maxBoost 增大')
  } finally {
    server.kill()
  }
  console.log(ok ? '\n✅ 图片全局亮度（尼特）生效：等效 rolloff 换算，预览/导出同式' : '\n❌ 图片全局亮度异常')
  process.exitCode = ok ? 0 : 1
}

main().catch((e) => { console.error('❌', e.message); process.exit(1) })
