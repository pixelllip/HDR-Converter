// 验证图片页「亮度滚降 / 直接全局亮度」两模式共存时的控件显隐、参数发送与切换换算。
// 用法：node_modules\electron\dist\electron.exe tests\verify_image_brightness_modes_ui.js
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
  await win.loadFile(path.join(ROOT, 'views', 'image.html'))
  await new Promise((r) => setTimeout(r, 800))
  const init = await win.webContents.executeJavaScript(`(() => {
    const $ = (id) => document.getElementById(id)
    return {
      rolloffVisible: $('rolloffField').style.display !== 'none', globalHidden: $('globalBrightnessField').style.display === 'none',
      active: document.querySelector('#brightnessModeSeg .seg-btn.active')?.dataset.mode,
      r: $('rolloff').value, rv: $('rolloffValue').value, actual: $('rolloffActualBrightness').textContent,
      settings: getCurrentSettings(), hasRolloff: Object.prototype.hasOwnProperty.call(getCurrentSettings(), 'rolloff'),
      hasGlobal: Object.prototype.hasOwnProperty.call(getCurrentSettings(), 'globalBrightnessNits')
    }
  })()`)
  check(init.rolloffVisible && init.globalHidden && init.active === 'rolloff', '默认亮度滚降模式：显示滚降控件、隐藏直接全局亮度', JSON.stringify({ rolloffVisible: init.rolloffVisible, globalHidden: init.globalHidden, active: init.active }))
  check(init.r === '0.45' && init.rv === '0.450' && init.actual === '336.7', '滚降模式默认 r=0.45 且显示实际全局亮度 336.7 尼特', JSON.stringify({ r: init.r, rv: init.rv, actual: init.actual }))
  check(init.hasRolloff && !init.hasGlobal && init.settings.rolloff === 0.45, '滚降模式 getCurrentSettings 只发 rolloff=0.45', JSON.stringify(init.settings))

  const step1 = await win.webContents.executeJavaScript(`(() => {
    document.querySelector('#brightnessModeSeg .seg-btn[data-mode="global"]').click()
    const $ = (id) => document.getElementById(id)
    const s = getCurrentSettings()
    return { rolloffHidden: $('rolloffField').style.display === 'none', globalVisible: $('globalBrightnessField').style.display !== 'none',
      active: document.querySelector('#brightnessModeSeg .seg-btn.active')?.dataset.mode,
      g: $('globalBrightness').value, gv: $('globalBrightnessValue').value, min: $('globalBrightness').min, max: $('globalBrightness').max,
      settings: s, hasRolloff: Object.prototype.hasOwnProperty.call(s, 'rolloff'), hasGlobal: Object.prototype.hasOwnProperty.call(s, 'globalBrightnessNits') }
  })()`)
  check(step1.rolloffHidden && step1.globalVisible && step1.active === 'global', '点击「直接全局亮度」：切换到全局亮度控件', JSON.stringify({ active: step1.active }))
  check(step1.g === '337' && step1.gv === '337' && step1.min === '203' && step1.max === '500', '切换时按实际亮度换算：G=round(336.65)=337，范围 203~500', JSON.stringify({ g: step1.g, min: step1.min, max: step1.max }))
  check(step1.hasGlobal && !step1.hasRolloff && step1.settings.globalBrightnessNits === 337, '全局模式 getCurrentSettings 只发 globalBrightnessNits=337', JSON.stringify(step1.settings))

  const step2 = await win.webContents.executeJavaScript(`(() => {
    const $ = (id) => document.getElementById(id)
    const p = $('hdrIntensity'); p.value = '1000'; p.dispatchEvent(new Event('input', { bubbles: true })); p.dispatchEvent(new Event('change', { bubbles: true }))
    const a = { g: $('globalBrightness').value, max: $('globalBrightness').max }
    const g = $('globalBrightness'); g.value = '450'; g.dispatchEvent(new Event('input', { bubbles: true })); g.dispatchEvent(new Event('change', { bubbles: true }))
    const b = { gv: $('globalBrightnessValue').value, settings: getCurrentSettings().globalBrightnessNits }
    const w = $('whiteNits'); w.value = '300'; w.dispatchEvent(new Event('change', { bubbles: true }))
    const c = { g: $('globalBrightness').value, min: $('globalBrightness').min, max: $('globalBrightness').max, white: getCurrentSettings().whiteNits }
    const gv = $('globalBrightnessValue'); gv.value = '280'; gv.dispatchEvent(new Event('change', { bubbles: true }))
    const d = { g: $('globalBrightness').value, settings: getCurrentSettings().globalBrightnessNits }
    return { a, b, c, d }
  })()`)
  check(step2.a.g === '337' && step2.a.max === '1000', '全局模式改峰值 500→1000：G 保持 337（绝对尼特），上限放宽', JSON.stringify(step2.a))
  check(step2.b.gv === '450' && step2.b.settings === 450, '直接输入全局亮度 450：保存 450', JSON.stringify(step2.b))
  check(step2.c.g === '450' && step2.c.min === '300' && step2.c.white === 300, '参考白升到 300：G 保持 450、下限跟随 300', JSON.stringify(step2.c))
  check(step2.d.g === '300' && step2.d.settings === 300, '输入 G=280 < 参考白 300：钳到 300', JSON.stringify(step2.d))

  const step3 = await win.webContents.executeJavaScript(`(() => {
    const $ = (id) => document.getElementById(id)
    const g = $('globalBrightness'); g.value = '450'; g.dispatchEvent(new Event('input', { bubbles: true })); g.dispatchEvent(new Event('change', { bubbles: true }))
    document.querySelector('#brightnessModeSeg .seg-btn[data-mode="rolloff"]').click()
    const s1 = getCurrentSettings()
    const a = { r: $('rolloff').value, rv: $('rolloffValue').value, actual: $('rolloffActualBrightness').textContent, active: document.querySelector('#brightnessModeSeg .seg-btn.active')?.dataset.mode, settings: s1 }
    const p = $('hdrIntensity'); p.value = '500'; p.dispatchEvent(new Event('input', { bubbles: true })); p.dispatchEvent(new Event('change', { bubbles: true }))
    const b = { r: $('rolloff').value, actual: $('rolloffActualBrightness').textContent }
    const r = $('rolloff'); r.value = '0.5'; r.dispatchEvent(new Event('input', { bubbles: true })); r.dispatchEvent(new Event('change', { bubbles: true }))
    const c = { rv: $('rolloffValue').value, actual: $('rolloffActualBrightness').textContent, settings: getCurrentSettings() }
    return { a, b, c }
  })()`)
  check(step3.a.active === 'rolloff' && step3.a.r === '0.214' && step3.a.rv === '0.214', '切回滚降模式：G=450 → r=(450-300)/(1000-300)=0.214285… 保留 0.001 为 0.214', JSON.stringify({ r: step3.a.r, rv: step3.a.rv }))
  check(step3.a.actual === '449.8' && step3.a.settings.rolloff === 0.214 && !('globalBrightnessNits' in step3.a.settings), '滚降模式显示实际全局亮度 300+700×0.214≈449.8 尼特，设置只发 rolloff', JSON.stringify({ actual: step3.a.actual, settings: step3.a.settings }))
  check(step3.b.r === '0.214' && step3.b.actual === '342.8', '滚降模式改峰值 1000→500：r 不变 0.214，实际全局亮度随峰值更新为 342.8 尼特', JSON.stringify(step3.b))
  check(step3.c.rv === '0.500' && step3.c.actual === '400.0' && step3.c.settings.rolloff === 0.5, '拖动滚降系数到 0.5：显示实际全局亮度 400.0 尼特', JSON.stringify({ rv: step3.c.rv, actual: step3.c.actual }))

  clearTimeout(guard)
  app.exit(failed ? 1 : 0)
}).catch((e) => { console.error(e); clearTimeout(guard); app.exit(1) })
