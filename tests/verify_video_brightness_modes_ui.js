'use strict'
// 验证视频页「亮度滚降 / 直接全局亮度」两模式共存（与图片页同构）：
//   - 默认滚降模式 r=0.450、实际基带全局亮度 336.7 nit；
//   - 切换直接全局亮度按实际亮度换算 G=337，currentRolloff / agtmAnalysisSettings 使用同一 r_eff；
//   - 全局模式改峰值保持 G（绝对尼特）、按 [参考白,峰值] 钳制；
//   - 切回滚降 r=(G-参考白)/(峰值-参考白) 保留 0.001；滚降模式改峰值/系数实际亮度实时更新；
//   - Eclipsa 口径提示标明“基带全局亮度，动态映射前”。
// 用法：node_modules\electron\dist\electron.exe tests\verify_video_brightness_modes_ui.js
const { app, BrowserWindow } = require('electron')
const path = require('path')
const systemTheme = require('../system_theme')
const ROOT = path.join(__dirname, '..')
let failed = false
function check(ok, label, detail) { console.log((ok ? 'PASS ' : 'FAIL ') + label + (detail ? ' — ' + detail : '')); if (!ok) failed = true }
const guard = setTimeout(() => { console.error('TIMEOUT'); app.exit(1) }, 30000)
app.whenReady().then(async () => {
  systemTheme.registerSystemTheme()
  const win = new BrowserWindow({ show: false, width: 1100, height: 1000, webPreferences: { preload: path.join(ROOT, 'preload.js'), contextIsolation: true, nodeIntegration: false, webSecurity: false } })
  await win.loadFile(path.join(ROOT, 'views', 'video.html'))
  await new Promise((r) => setTimeout(r, 900))

  const init = await win.webContents.executeJavaScript(`(() => {
    const $ = (id) => document.getElementById(id)
    return {
      rolloffVisible: $('rolloffParam').style.display !== 'none', globalHidden: $('globalBrightnessParam').style.display === 'none',
      active: document.querySelector('#videoBrightnessModeSeg .seg-btn.active')?.dataset.mode,
      r: $('videoRolloff').value, rv: $('videoRolloffValue').value, actual: $('videoRolloffActualBrightness').textContent,
      eff: currentRolloff(), agtm: agtmAnalysisSettings().rolloff,
      ig: $('videoImageGamma').value, igv: $('videoImageGammaValue').value, effIg: currentImageGamma(), agtmIg: agtmAnalysisSettings().imageGamma,
      note: $('videoBrightnessScopeNote').textContent
    }
  })()`)
  check(init.rolloffVisible && init.globalHidden && init.active === 'rolloff', '默认亮度滚降模式：显示滚降控件、隐藏直接全局亮度', JSON.stringify({ active: init.active }))
  check(init.r === '0.45' && init.rv === '0.450' && init.actual === '336.7', '默认 r=0.45 且显示实际基带全局亮度 336.7 尼特', JSON.stringify({ r: init.r, rv: init.rv, actual: init.actual }))
  check(init.eff === 0.45 && init.agtm === 0.45, '滚降模式 currentRolloff / analyze-eclipsa 同取 r_eff=0.45', JSON.stringify({ eff: init.eff, agtm: init.agtm }))
  check(init.ig === '1' && init.igv === '1.00' && init.effIg === 1 && init.agtmIg === 1, '伽马默认 1.00：currentImageGamma / analyze-eclipsa 同取 imageGamma=1', JSON.stringify({ ig: init.ig, igv: init.igv, effIg: init.effIg, agtmIg: init.agtmIg }))

  const step1 = await win.webContents.executeJavaScript(`(() => {
    document.querySelector('#videoBrightnessModeSeg .seg-btn[data-mode="global"]').click()
    const $ = (id) => document.getElementById(id)
    const eff = currentRolloff(); const ag = agtmAnalysisSettings()
    return { rolloffHidden: $('rolloffParam').style.display === 'none', globalVisible: $('globalBrightnessParam').style.display !== 'none',
      active: document.querySelector('#videoBrightnessModeSeg .seg-btn.active')?.dataset.mode,
      g: $('videoGlobalBrightness').value, gv: $('videoGlobalBrightnessValue').value, min: $('videoGlobalBrightness').min, max: $('videoGlobalBrightness').max,
      eff, agtm: ag.rolloff, key: agtmAnalysisKey(ag), want: (337 - 203) / (500 - 203) }
  })()`)
  check(step1.rolloffHidden && step1.globalVisible && step1.active === 'global', '点击「直接全局亮度」：切换到全局亮度控件', JSON.stringify({ active: step1.active }))
  check(step1.g === '337' && step1.gv === '337' && step1.min === '203' && step1.max === '500', '切换按实际亮度换算 G=round(336.65)=337，范围 203~500', JSON.stringify({ g: step1.g, min: step1.min, max: step1.max }))
  check(Math.abs(step1.eff - step1.want) < 1e-12 && step1.eff === step1.agtm && step1.key.includes(String(step1.eff)), '直接模式 currentRolloff == agtmAnalysisSettings.rolloff == (337-203)/(500-203)，且进入 AGTM 缓存键', JSON.stringify({ eff: step1.eff, agtm: step1.agtm }))

  const step2 = await win.webContents.executeJavaScript(`(() => {
    const $ = (id) => document.getElementById(id)
    const g = $('videoGlobalBrightness'); g.value = '225'; g.dispatchEvent(new Event('input', { bubbles: true })); g.dispatchEvent(new Event('change', { bubbles: true }))
    const a = { gv: $('videoGlobalBrightnessValue').value, eff: currentRolloff(), agtm: agtmAnalysisSettings().rolloff, want: 22 / 297 }
    const p = $('videoHdrIntensity'); p.value = '1000'; p.dispatchEvent(new Event('input', { bubbles: true })); p.dispatchEvent(new Event('change', { bubbles: true }))
    const b = { g: $('videoGlobalBrightness').value, max: $('videoGlobalBrightness').max, eff: currentRolloff(), agtm: agtmAnalysisSettings().rolloff, want: 22 / 797, key: agtmAnalysisKey(agtmAnalysisSettings()) }
    const w = $('videoWhiteNits'); w.value = '300'; w.dispatchEvent(new Event('input', { bubbles: true })); w.dispatchEvent(new Event('change', { bubbles: true }))
    const c = { g: $('videoGlobalBrightness').value, min: $('videoGlobalBrightness').min, max: $('videoGlobalBrightness').max, eff: currentRolloff(), agtm: agtmAnalysisSettings().rolloff, white: $('videoWhiteNits').value }
    return { a, b, c }
  })()`)
  check(step2.a.gv === '225' && Math.abs(step2.a.eff - step2.a.want) < 1e-12 && step2.a.eff === step2.a.agtm, '直接模式 G=225：r_eff=(225-203)/(500-203)=22/297，预览/分析同源', JSON.stringify({ eff: step2.a.eff, want: step2.a.want }))
  check(step2.b.g === '225' && step2.b.max === '1000' && Math.abs(step2.b.eff - step2.b.want) < 1e-12 && step2.b.eff === step2.b.agtm, '直接模式峰值 500→1000：G 保持 225（绝对尼特），r_eff 自动变为 22/797，AGTM 缓存键随之变化', JSON.stringify({ g: step2.b.g, eff: step2.b.eff }))
  check(step2.c.g === '300' && step2.c.min === '300' && step2.c.eff === 0 && step2.c.agtm === 0, '参考白升到 300 > G225：G 钳到 300，r_eff=0', JSON.stringify(step2.c))

  const step3 = await win.webContents.executeJavaScript(`(() => {
    const $ = (id) => document.getElementById(id)
    const g = $('videoGlobalBrightness'); g.value = '450'; g.dispatchEvent(new Event('input', { bubbles: true })); g.dispatchEvent(new Event('change', { bubbles: true }))
    document.querySelector('#videoBrightnessModeSeg .seg-btn[data-mode="rolloff"]').click()
    const a = { r: $('videoRolloff').value, rv: $('videoRolloffValue').value, actual: $('videoRolloffActualBrightness').textContent, active: document.querySelector('#videoBrightnessModeSeg .seg-btn.active')?.dataset.mode, eff: currentRolloff(), agtm: agtmAnalysisSettings().rolloff }
    const p = $('videoHdrIntensity'); p.value = '500'; p.dispatchEvent(new Event('input', { bubbles: true })); p.dispatchEvent(new Event('change', { bubbles: true }))
    const b = { r: $('videoRolloff').value, actual: $('videoRolloffActualBrightness').textContent, eff: currentRolloff() }
    const r = $('videoRolloff'); r.value = '0.5'; r.dispatchEvent(new Event('input', { bubbles: true })); r.dispatchEvent(new Event('change', { bubbles: true }))
    const c = { rv: $('videoRolloffValue').value, actual: $('videoRolloffActualBrightness').textContent, eff: currentRolloff(), agtm: agtmAnalysisSettings().rolloff }
    return { a, b, c }
  })()`)
  check(step3.a.active === 'rolloff' && step3.a.r === '0.214' && step3.a.rv === '0.214', '切回滚降：G=450、参考白300、峰值1000 → r=(450-300)/(1000-300) 保留 0.001 为 0.214', JSON.stringify({ r: step3.a.r, rv: step3.a.rv }))
  check(step3.a.actual === '449.8' && step3.a.eff === 0.214 && step3.a.agtm === 0.214, '滚降模式显示实际基带全局亮度 300+700×0.214=449.8 尼特，r_eff=0.214 供预览/导出/分析', JSON.stringify({ actual: step3.a.actual, eff: step3.a.eff }))
  check(step3.b.r === '0.214' && step3.b.actual === '342.8' && step3.b.eff === 0.214, '滚降模式峰值 1000→500：r 保持 0.214，实际亮度更新为 342.8 尼特', JSON.stringify(step3.b))
  check(step3.c.rv === '0.500' && step3.c.actual === '400.0' && step3.c.eff === 0.5 && step3.c.agtm === 0.5, '滚降系数改 0.5：实际亮度 400.0 尼特，r_eff=0.5', JSON.stringify({ actual: step3.c.actual, eff: step3.c.eff }))

  const step4 = await win.webContents.executeJavaScript(`(() => {
    const g = document.getElementById('videoImageGamma'); const gv = document.getElementById('videoImageGammaValue')
    const keyBefore = agtmAnalysisKey(agtmAnalysisSettings())
    g.value = '0.8'; g.dispatchEvent(new Event('input', { bubbles: true }))
    const a = { gv: gv.value, eff: currentImageGamma(), agtm: agtmAnalysisSettings().imageGamma, key: agtmAnalysisKey(agtmAnalysisSettings()) }
    gv.value = '1.2'; gv.dispatchEvent(new Event('input', { bubbles: true }))
    const b = { g: g.value, eff: currentImageGamma(), agtm: agtmAnalysisSettings().imageGamma }
    return { keyBefore, a, b }
  })()`)
  check(step4.a.gv === '0.80' && step4.a.eff === 0.8 && step4.a.agtm === 0.8 && step4.a.key.includes('0.8') && step4.a.key !== step4.keyBefore, '伽马 0.8：预览/导出/analyze-eclipsa 同取 imageGamma，AGTM 缓存键随伽马变化', JSON.stringify(step4.a))
  check(step4.b.g === '1.2' && step4.b.eff === 1.2 && step4.b.agtm === 1.2, '伽马输入框改 1.2：滑块跟随，get 值 1.2', JSON.stringify(step4.b))

  const step5 = await win.webContents.executeJavaScript(`(() => {
    const f = document.getElementById('videoFormatSelect'); f.value = 'eclipsa'; f.dispatchEvent(new Event('change', { bubbles: true }))
    return { format: f.value, note: document.getElementById('videoBrightnessScopeNote').textContent }
  })()`)
  check(step5.format === 'eclipsa' && /Eclipsa/.test(step5.note) && /基带全局亮度/.test(step5.note) && /动态映射前/.test(step5.note), 'Eclipsa 输出：口径提示标明为基带全局亮度（逐窗动态映射前）', step5.note)
  clearTimeout(guard)
  app.exit(failed ? 1 : 0)
}).catch((e) => { console.error(e); clearTimeout(guard); app.exit(1) })
