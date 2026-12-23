const { app, BrowserWindow, ipcMain, dialog, shell } = require('electron')
const path = require('path')
const fs = require('fs')
const http = require('http')
const os = require('os')
const { spawn, exec } = require('child_process')
const videoConverter = require('./video_converter')
const systemTheme = require('./system_theme')

// 启用 Chromium CanvasHDR feature：Electron 默认不暴露 HTMLCanvasElement.configureHighDynamicRange
// （探测验证：appendSwitch 前 API undefined / 后 function），HDR 实时预览画布依赖它拿到 extended
// 模式（用户系统 Windows HDR 开启时 dynamic-range: high）。必须在 app ready 前设置。
app.commandLine.appendSwitch('enable-features', 'CanvasHDR')

// 修复 Windows PowerShell/CMD 默认 GBK 终端下后端中文日志乱码：
// 后端子进程用 UTF-8 输出，父进程按 UTF-8 解码后转发。
if (process.platform === 'win32') {
  try {
    process.env.PYTHONIOENCODING = 'utf-8'
  } catch (e) { /* ignore */ }
}

// 批量转换最大并发 = 核心数/2 + 1（与后端 ConversionSemaphore 一致）
const MAX_CONCURRENCY = Math.max(1, Math.floor(os.cpus().length / 2) + 1)

// ---------- 后端进程管理 ----------
let backendProcess = null
let backendPort = null
let backendStarting = null

// 打包后：被外部进程（hdrconv.exe）读取的资源在 resources/app.asar.unpacked。
// 不能用 existsSync 判断——asar 里即使只有 stub/副本 existsSync 也可能为 true，但 spawn/System.load 打不开。
// 用 app.isPackaged 确定性选择：打包 → 解包目录；开发(npm start) → __dirname。
// 注意：spawn 的 cwd 必须是真实目录（打包后 __dirname 是 app.asar 文件 → ENOENT），用 resourcesPath。
function resourcePath(rel) {
  if (app.isPackaged) return path.join(process.resourcesPath, 'app.asar.unpacked', rel)
  return path.join(__dirname, rel)
}

const MAIN_CWD = app.isPackaged ? process.resourcesPath : __dirname

// ---------- 后端引擎：Rust（hdrconv serve）唯一引擎 ----------
// Kotlin JVM 后端已停止维护并归档到 archive/kotlin-backend/（不再作为回退引擎）。
let backendEngine = null // 实际生效引擎（恒为 'rust'）

/** 解析 hdrconv.exe（打包 → asarUnpack；开发 → __dirname 下 release 构建） */
function resolveRustExecutable() {
  const candidates = [
    resourcePath(path.join('backend', 'rust', 'target', 'release', 'hdrconv.exe')),
    path.join(__dirname, 'backend', 'rust', 'target', 'release', 'hdrconv.exe')
  ]
  for (const c of candidates) {
    try { if (fs.existsSync(c)) return c } catch (e) { /* ignore */ }
  }
  return null
}
const RUST_EXE = resolveRustExecutable()

/** 发起 HTTP JSON 请求 */
function httpJson(method, route, body) {
  return new Promise((resolve, reject) => {
    const payload = body ? JSON.stringify(body) : null
    const req = http.request({
      host: '127.0.0.1',
      port: backendPort,
      path: route,
      method,
      headers: payload
        ? { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(payload) }
        : {}
    }, (res) => {
      let data = ''
      res.on('data', (c) => (data += c))
      res.on('end', () => {
        // HTTP 错误必须 reject，与 httpBinary 保持一致。
        // 原实现不看 statusCode，把后端 500 的 {"error":"预览失败"} 当成**正常返回值**
        // resolve 给渲染进程 → 前端只看到 undefined 字段，报出"后端未返回图像"这类误导提示。
        if (res.statusCode >= 400) {
          let detail = String(data).slice(0, 200)
          try {
            const j = JSON.parse(data)
            if (j && j.error) detail = String(j.error)
          } catch (e) { /* 错误体不是 JSON，保留原文 */ }
          reject(new Error('后端请求失败 ' + res.statusCode + ': ' + detail))
          return
        }
        try {
          resolve(JSON.parse(data))
        } catch (e) {
          reject(new Error('后端响应解析失败: ' + String(data).slice(0, 200)))
        }
      })
    })
    req.on('error', reject)
    // 防止请求永久挂起（后端冷启动时 connect 可能阻塞很久）
    req.setTimeout(30000, () => {
      req.destroy(new Error('后端请求超时(30s): ' + method + ' ' + route))
    })
    if (payload) req.write(payload)
    req.end()
  })
}

/** 轮询 /health 直到后端 HTTP 服务真正就绪（端口行先于服务监听，必须等待） */
function waitBackendReady(port, timeoutMs = 30000) {
  const deadline = Date.now() + timeoutMs
  return new Promise((resolve, reject) => {
    const poll = async () => {
      try {
        const res = await httpJson('GET', '/health')
        if (res && res.status === 'ok') return resolve()
      } catch (e) { /* 服务未就绪，继续轮询 */ }
      if (Date.now() >= deadline) return reject(new Error('后端 HTTP 服务就绪超时'))
      setTimeout(poll, 200)
    }
    poll()
  })
}

/**
 * 启动一种后端引擎并等待 HTTP 就绪。
 * 成功 → 写入 backendPort / backendEngine，resolve(true)；失败 → 清理进程，resolve(false)。
 */
function tryStartEngine(label, exe, args) {
  return new Promise((resolve) => {
    // Electron 桌面端默认尝试 CUDA 后端（HDRCONV_GPU=1）：能否真正启用由 hdrconv 自行判定
    // （未编译 gpu feature / 无 NVIDIA 卡 / DLL 缺失 → GPU 不可用，自动回退 CPU）；
    // 需要强制纯 CPU 时可显式设 HDRCONV_GPU=0。此前未设置 → Rust 后端即使带 GPU 符号也始终走 CPU。
    const backendEnv = { ...process.env }
    if (!backendEnv.HDRCONV_GPU) backendEnv.HDRCONV_GPU = '1'
    backendProcess = spawn(exe, args, { cwd: MAIN_CWD, windowsHide: true, env: backendEnv })
    // 显式按 UTF-8 解码后端子进程的字节流，避免 Windows 终端按 GBK 显示中文乱码
    if (backendProcess.stdout && typeof backendProcess.stdout.setEncoding === 'function') {
      backendProcess.stdout.setEncoding('utf8')
    }
    if (backendProcess.stderr && typeof backendProcess.stderr.setEncoding === 'function') {
      backendProcess.stderr.setEncoding('utf8')
    }
    console.log('[backend] 引擎 ' + label + ' 启动: ' + exe + ' ' + args.join(' '))
    let stdout = ''
    let stderr = ''
    let settled = false
    const fail = (msg) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      console.warn('[backend] ' + label + ' 启动失败: ' + String(msg || '').slice(-300))
      killBackendProcess()
      resolve(false)
    }
    const timer = setTimeout(() => fail(stderr || '无输出（超时）'), 25000)

    backendProcess.stdout.on('data', (d) => {
      const text = d.toString()
      stdout += text
      // 转发后端日志到主进程控制台（便于排查 GPU/引擎状态）
      process.stdout.write('[backend] ' + text)
      const m = stdout.match(/HDR_BACKEND_PORT:(\d+)/)
      if (m && !backendPort) {
        backendPort = parseInt(m[1], 10)
        // 端口行先于 HTTP 服务就绪，必须等 /health 可访问后再 resolve，否则首个请求会 ECONNREFUSED
        waitBackendReady(backendPort, 30000)
          .then(() => {
            if (settled) return
            settled = true
            clearTimeout(timer)
            backendEngine = label
            resolve(true)
          })
          .catch((err) => fail(err && err.message))
      }
    })
    backendProcess.stderr.on('data', (d) => {
      const text = d.toString()
      stderr += text
      process.stderr.write('[backend] ' + text)
    })
    backendProcess.on('error', (err) => fail(err && err.message))
    backendProcess.on('exit', () => {
      // 就绪前退出 → 失败；就绪后退出 → 清空状态（下一请求重新拉起）
      if (!settled) {
        fail('进程提前退出')
      } else if (backendProcess) {
        backendProcess = null
        backendPort = null
        backendStarting = null
      }
    })
  })
}

/** 杀掉当前后端进程（taskkill /T /F：java 启动器壳/hdrconv 直进程都可靠） */
function killBackendProcess() {
  const pid = backendProcess && backendProcess.pid
  backendProcess = null
  backendPort = null
  backendStarting = null
  if (pid) {
    try {
      spawn('taskkill', ['/PID', String(pid), '/T', '/F'], { windowsHide: true, stdio: 'ignore' })
    } catch (e) { /* ignore */ }
  }
}

/** 确保后端已启动，返回端口（Rust 唯一引擎；Kotlin 已存档，不再回退） */
function ensureBackend() {
  if (backendPort && backendProcess && !backendProcess.killed) {
    return Promise.resolve(backendPort)
  }
  if (backendStarting) return backendStarting

  backendStarting = (async () => {
    if (!RUST_EXE) {
      throw new Error('未找到 hdrconv.exe（Rust 引擎）。Kotlin 后端已归档（archive/kotlin-backend/），请先构建 Rust 引擎')
    }
    if (await tryStartEngine('rust', RUST_EXE, ['serve', '--port', '0'])) {
      console.log('[backend] 后端引擎 = Rust（hdrconv serve）')
      return backendPort
    }
    throw new Error('后端启动失败（Rust 引擎不可用；Kotlin 已归档不再回退）')
  })().finally(() => {
    if (backendProcess && backendEngine) backendStarting = null
  })
  return backendStarting
}

/** 轮询转换进度并转发给渲染进程 */
async function runWithProgress(sender, method, route, body) {
  await ensureBackend()
  let finished = false
  const timer = setInterval(async () => {
    if (finished) return
    try {
      const p = await httpJson('GET', '/progress')
      sender.send('conversion-progress', {
        value: parseFloat(p.value) || 0,
        active: p.active === 'true',
        message: p.message || ''
      })
    } catch (e) { /* 忽略瞬时错误 */ }
  }, 200)

  try {
    return await httpJson(method, route, body)
  } finally {
    finished = true
    clearInterval(timer)
  }
}

/** 用 nvidia-smi 获取真实 GPU 型号用于界面展示（后端 /status 的 gpuName 只是固定字符串）。
 *  实际编码由后端自动选择：GPU/CUDA 可用时走 CUDA（nativeApplyHdrTransform），失败才回退 CPU。 */
function detectGpu() {
  return new Promise((resolve) => {
    exec('nvidia-smi --query-gpu=name --format=csv,noheader', { timeout: 5000 }, (err, stdout) => {
      if (err) {
        resolve({ hasGpu: false, gpuName: '' })
      } else {
        const name = (stdout || '').trim().split('\n')[0]
        resolve({ hasGpu: true, gpuName: name || 'NVIDIA GPU' })
      }
    })
  })
}

/**
 * 启动时清理历史遗留的孤儿后端进程（旧版本崩溃/强杀残留：java 的 hdr-converter-backend 为存档期遗留，
 * hdrconv serve 为本版本引擎）。在 createWindow 之前 await，确保不会误杀本实例随后拉起的后端。
 */
function sweepOrphanBackends() {
  return new Promise((resolve) => {
    const script =
      "(Get-CimInstance Win32_Process | " +
      "Where-Object { ($_.Name -eq 'java.exe' -and $_.CommandLine -like '*hdr-converter-backend*') " +
      " -or ($_.Name -eq 'hdrconv.exe' -and $_.CommandLine -like '*serve*') } | " +
      "ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue })"
    try {
      exec(`powershell -NoProfile -NonInteractive -Command "${script}"`, { timeout: 15000, windowsHide: true }, () => resolve())
    } catch (e) {
      resolve()
    }
  })
}

// ---------- 窗口 ----------
function createWindow() {
  // 打包后资源在 app.asar.unpacked；开发模式读 __dirname/assets
  // Windows 任务栏/Dock/Alt-Tab 都依赖这里，缺失就显示默认 Electron 图标
  const iconPath = app.isPackaged
    ? path.join(process.resourcesPath, 'app.asar.unpacked', 'assets', 'logo.ico')
    : path.join(__dirname, 'assets', 'logo.ico')

  const win = new BrowserWindow({
    width: 1320,
    height: 920,
    // 防止缩到布局崩溃（392px 参数面板 + 预览区最小可用宽度）
    minWidth: 1000,
    minHeight: 680,
    title: 'HDR Converter',
    icon: iconPath,
    // 与深色主题 --surface 一致，避免启动时白闪
    backgroundColor: '#141218',
    autoHideMenuBar: true,
    webPreferences: {
      preload: path.join(__dirname, 'preload.js'),
      nodeIntegration: false,
      contextIsolation: true,
      webSecurity: false
    }
  })

  // 开发模式热重载：保存前端文件后窗口自动刷新（打包后不启用）
  if (!app.isPackaged) setupDevReload(win)

  win.loadFile(path.join(__dirname, 'views', 'home.html'))
}

// 开发模式：监听 views/（home·image·video + md3.css/js）与 preload.js 变化，防抖后刷新窗口，并自动弹出独立 DevTools。
// 监听整个目录而非单个文件，兼容编辑器"先写临时文件再改名"的原子保存方式。
// 注意：转换进行中保存会刷新界面状态（后端任务不受影响）；改 main.js / video_converter.js 仍需重启应用。
function setupDevReload(win) {
  const watched = new Set(['home.html', 'image.html', 'video.html', 'md3.css', 'md3.js', 'preload.js'])
  let reloadTimer = null
  let devToolsOpened = false

  // 注意：这里**没有** options 参数。原先写的 `{ interval: 200 }` 是无效选项
  // （interval 属于 fs.watchFile 的轮询；fs.watch 在 Windows 走 ReadDirectoryChangesW，
  // 是事件驱动、不接受 interval），Node 会静默忽略它 —— 即那个"200ms 间隔"从未生效。
  // 真正的防抖由下面的 150ms reloadTimer 负责。
  const watcher = fs.watch(path.join(__dirname, 'views'), (_eventType, filename) => {
    if (!filename || !watched.has(filename)) return
    if (reloadTimer) clearTimeout(reloadTimer)
    reloadTimer = setTimeout(() => {
      if (!win.isDestroyed()) win.webContents.reload()
    }, 150)
  })

  // preload.js 变化也会触发刷新（主目录级别，另加一个 watcher）
  const preloadWatcher = fs.watch(__dirname, (_eventType, filename) => {
    if (filename !== 'preload.js') return
    if (reloadTimer) clearTimeout(reloadTimer)
    reloadTimer = setTimeout(() => {
      if (!win.isDestroyed()) win.webContents.reload()
    }, 150)
  })

  win.webContents.on('did-finish-load', () => {
    if (!devToolsOpened && !win.isDestroyed()) {
      devToolsOpened = true
      win.webContents.openDevTools({ mode: 'detach' })
    }
  })

  // 关闭主窗口时先关掉 detached DevTools 窗口：
  // DevTools 是独立 BrowserWindow，不关掉会让 window-all-closed 不触发 → app 不退出 → 后端 JVM 残留。
  win.on('close', () => {
    if (!win.isDestroyed()) {
      try { win.webContents.closeDevTools() } catch (e) { /* ignore */ }
    }
  })

  win.on('closed', () => {
    if (reloadTimer) clearTimeout(reloadTimer)
    watcher.close()
    preloadWatcher.close()
  })

  console.log('[dev] 热重载已启用：保存 views/（home·image·video + md3.css/js）或 preload.js 后窗口自动刷新')
}

// ---------- 系统主题色（MD3 动态取色，供 views/md3.js 的 applySystemTheme 使用） ----------
// 实现在 system_theme.js（独立成模块是为了能被 tests/verify_system_theme.js 复用验证）。
// 必须在创建窗口前注册：渲染端是**同步**取值（sendSync），窗口一加载就会调。
systemTheme.registerSystemTheme()

// ---------- IPC ----------
ipcMain.handle('select-input-image', async () => {
  const { canceled, filePaths } = await dialog.showOpenDialog({
    title: '选择输入图片',
    properties: ['openFile'],
    filters: [{ name: 'Images', extensions: ['png', 'jpg', 'jpeg', 'webp', 'bmp', 'gif'] }]
  })
  if (canceled) return null
  return filePaths[0]
})

ipcMain.handle('select-input-images', async () => {
  const { canceled, filePaths } = await dialog.showOpenDialog({
    title: '选择多张输入图片',
    properties: ['openFile', 'multiSelections'],
    filters: [{ name: 'Images', extensions: ['png', 'jpg', 'jpeg', 'webp', 'bmp', 'gif'] }]
  })
  if (canceled) return null
  return filePaths
})

// 选择输入文件夹并扫描其中的图片文件
ipcMain.handle('select-input-folder', async () => {
  const { canceled, filePaths } = await dialog.showOpenDialog({
    title: '选择输入文件夹（导入其中的图片）',
    properties: ['openDirectory']
  })
  if (canceled || !filePaths[0]) return null
  const folder = filePaths[0]
  const exts = new Set(['.png', '.jpg', '.jpeg', '.webp', '.bmp', '.gif'])
  try {
    const entries = await fs.promises.readdir(folder, { withFileTypes: true })
    const files = entries
      .filter((e) => e.isFile() && exts.has(path.extname(e.name).toLowerCase()))
      .map((e) => path.join(folder, e.name))
      .sort()
    return { folder, files }
  } catch (e) {
    return { folder, files: [] }
  }
})

// 首页统一选择：图片或视频（渲染进程按扩展名自动路由到对应页面）
ipcMain.handle('select-input-file', async () => {
  const { canceled, filePaths } = await dialog.showOpenDialog({
    title: '选择图片或视频',
    properties: ['openFile'],
    filters: [
      { name: '图片 / 视频', extensions: ['png', 'jpg', 'jpeg', 'webp', 'bmp', 'gif', 'mp4', 'mkv', 'mov', 'avi', 'webm', 'm4v', 'ts', 'mts'] },
      { name: '图片', extensions: ['png', 'jpg', 'jpeg', 'webp', 'bmp', 'gif'] },
      { name: '视频', extensions: ['mp4', 'mkv', 'mov', 'avi', 'webm', 'm4v', 'ts', 'mts'] }
    ]
  })
  if (canceled) return null
  return filePaths[0]
})

// 在资源管理器中显示输出文件/文件夹（文件不存在时打开其所在目录）
ipcMain.handle('open-output-folder', async (_event, filePath) => {
  if (!filePath) return { ok: false, message: '没有可打开的路径' }
  try {
    if (fs.existsSync(filePath)) {
      shell.showItemInFolder(filePath)
      return { ok: true }
    }
    const dir = path.dirname(filePath)
    const target = fs.existsSync(dir) ? dir : path.dirname(dir)
    const err = await shell.openPath(target)
    return err ? { ok: false, message: err } : { ok: true }
  } catch (e) {
    return { ok: false, message: e && e.message ? e.message : String(e) }
  }
})

// 选择批量输出文件夹
ipcMain.handle('select-output-folder', async () => {
  const { canceled, filePaths } = await dialog.showOpenDialog({
    title: '选择批量输出文件夹',
    properties: ['openDirectory', 'createDirectory']
  })
  if (canceled) return null
  return filePaths[0]
})

ipcMain.handle('select-output-path', async (_event, defaultPath) => {
  // 保存框必须带上后缀与保存类型过滤器：否则 Windows 显示「所有文件 (*.*)」，
  // 用户直接保存后产物就没有扩展名（预览/播放器会当成无类型文件）。
  const fp = defaultPath || 'hdr_output.png'
  const ext = path.extname(fp).slice(1).toLowerCase()
  const filter = ext === 'png'
    ? { name: 'HDR PNG 图片', extensions: ['png'] }
    : (ext === 'jpg' || ext === 'jpeg')
      ? { name: 'HDR JPEG 图片', extensions: ['jpg', 'jpeg'] }
      : { name: '图片', extensions: ['png', 'jpg', 'jpeg'] }
  const { canceled, filePath } = await dialog.showSaveDialog({
    title: '选择导出文件',
    defaultPath: fp,
    filters: [filter]
  })
  if (canceled || !filePath) return null
  // 用户在文件名里删掉后缀时补齐（有过滤器时 Windows 通常会自动补，这里兜底）
  if (!/\.[^.\\/]+$/.test(filePath)) return filePath.replace(/\.$/, '') + '.' + filter.extensions[0]
  return filePath
})

// 读取图片文件为 base64 data URL（用于预览）
ipcMain.handle('read-image-preview', async (_event, filePath) => {
  if (!filePath) return null
  try {
    const ext = path.extname(filePath).toLowerCase().replace('.', '')
    const mimeMap = { png: 'image/png', jpg: 'image/jpeg', jpeg: 'image/jpeg', webp: 'image/webp', bmp: 'image/bmp', gif: 'image/gif' }
    const mime = mimeMap[ext] || 'image/png'
    const data = await fs.promises.readFile(filePath)
    const base64 = data.toString('base64')
    return `data:${mime};base64,${base64}`
  } catch {
    return null
  }
})

// 获取转换方式信息（供转换前展示）
ipcMain.handle('get-backend-status', async () => {
  try {
    const port = await ensureBackend()
    const [status, gpu] = await Promise.all([httpJson('GET', '/status'), detectGpu()])
    const threads = parseInt(status.threads, 10) || 0
    const capacity = parseInt(status.capacity, 10) || 0
    let message = `CPU 多线程（${threads} 核）`
    if (status.method === 'cuda') {
      // 优先用 nvidia-smi 检测到的真实 GPU 名称
      const gpuDisplay = gpu.gpuName || status.gpuName || 'NVIDIA GPU'
      message = `CUDA 加速（${gpuDisplay}）`
    }
    if (gpu.hasGpu && status.method !== 'cuda') {
      message += ` · 检测到 ${gpu.gpuName}（当前编码使用 CPU）`
    }
    return {
      method: status.method || 'cpu',
      threads,
      capacity,
      message,
      hasGpu: gpu.hasGpu,
      gpuName: gpu.gpuName
    }
  } catch (err) {
    return { method: 'cpu', threads: 0, capacity: 0, message: '后端未就绪: ' + (err.message || err), hasGpu: false, gpuName: '' }
  }
})

// 批量转换：提交任务队列，轮询 /batch/progress 转发给渲染进程
ipcMain.handle('batch-convert-images', async (event, payload) => {
  const { jobs } = payload || {}
  if (!jobs || !jobs.length) throw new Error('没有可转换的任务')
  await ensureBackend()

  const sender = event.sender
  let finished = false
  const timer = setInterval(async () => {
    if (finished) return
    try {
      const p = await httpJson('GET', '/batch/progress')
      sender.send('batch-progress', {
        total: parseInt(p.total, 10) || 0,
        done: parseInt(p.done, 10) || 0,
        failed: parseInt(p.failed, 10) || 0,
        current: p.current || '',
        message: p.message || '',
        running: (p.running === true || p.running === 'true'),
        statuses: p.statuses || {}
      })
    } catch (e) { /* 忽略瞬时错误 */ }
  }, 200)

  try {
    return await httpJson('POST', '/batch/convert', { jobs, maxConcurrent: MAX_CONCURRENCY })
  } finally {
    finished = true
    clearInterval(timer)
  }
})

// 取消批量中的指定图片（尽力而为：待处理任务直接跳过，处理中任务在阶段间中止）
ipcMain.handle('batch-cancel-images', async (event, payload) => {
  const { inputPaths } = payload || {}
  if (!inputPaths || !inputPaths.length) return { ok: true }
  await ensureBackend()
  return httpJson('POST', '/batch/cancel', { inputPaths })
})

ipcMain.handle('convert-image', async (event, payload) => {
  const { inputPath, outputPath, settings, backendPreference } = payload || {}
  if (!inputPath) throw new Error('缺少输入图片')
  return runWithProgress(event.sender, 'POST', '/convert', {
    inputPath,
    outputPath,
    settings,
    backendPreference
  })
})

// 取消当前单张图片转换（尽力而为：后端在阶段间中止，返回 success=false message=已取消）
ipcMain.handle('cancel-image', async () => {
  await ensureBackend()
  return httpJson('POST', '/cancel', {})
})

// 实时预览转换（缩小尺寸快速处理）
ipcMain.handle('convert-preview', async (event, payload) => {
  const { inputPath, settings, mode } = payload || {}
  if (!inputPath) throw new Error('缺少输入图片')
  return runWithProgress(event.sender, 'POST', '/preview', {
    inputPath,
    settings,
    mode
  })
})

// 动态预览：前端 canvas 抓帧的 base64 dataUrl → 临时文件 → 后端 /preview（与
// convert-preview 同一图片 HDR 链路）→ 返回变换后 dataUrl。转换前播放源视频时
// 逐帧调用，实现「边播边看 HDR 效果」的动态预览（替代只有首帧的静态预览）。
ipcMain.handle('convert-preview-data', async (event, payload) => {
  const { dataUrl, settings, mode } = payload || {}
  if (!dataUrl) throw new Error('缺少预览图像数据')
  const base64 = dataUrl.slice(dataUrl.indexOf(',') + 1)
  const buf = Buffer.from(base64, 'base64')
  const ext = dataUrl.startsWith('data:image/png') ? 'png' : 'jpg'
  const tmp = path.join(os.tmpdir(), `hdr_dynpreview_${Date.now()}_${Math.floor(Math.random() * 1e6)}.${ext}`)
  await fs.promises.writeFile(tmp, buf)
  try {
    return await runWithProgress(event.sender, 'POST', '/preview', {
      inputPath: tmp,
      settings,
      mode
    })
  } finally {
    try { fs.unlinkSync(tmp) } catch (e) { /* ignore */ }
  }
})

// ---------- 视频转换（ffmpeg） ----------
let currentVideoCanceled = false
let eclipsaProc = null // 正在运行的 hdrconv attach-eclipsa 后处理子进程（路径1：与引擎解耦）

/** 杀掉 Eclipsa 后处理子进程（taskkill /T /F 杀整个进程树） */
function killEclipsaProc() {
  const pid = eclipsaProc && eclipsaProc.pid
  eclipsaProc = null
  if (pid) {
    try {
      spawn('taskkill', ['/PID', String(pid), '/T', '/F'], { windowsHide: true, stdio: 'ignore' })
    } catch (e) { /* ignore */ }
  }
}

/**
 * 路径 1：Eclipsa 后处理（与后端解码无关，独立后处理）——
 * spawn 随包分发的 hdrconv.exe attach-eclipsa，对已完成编码的 HDR10 MP4 附加
 * ST 2094-50 动态元数据。仅 HEVC（x265/nvenc）输出支持；失败时调用方回退 HDR10。
 */
function runHdrconvAttachEclipsa(hdr10Path, outputPath, opts, onProgress) {
  return new Promise((resolve, reject) => {
    if (!RUST_EXE) return reject(new Error('未找到 hdrconv.exe（Rust 引擎），无法附加 Eclipsa'))
    const args = ['attach-eclipsa', hdr10Path, '-o', outputPath]
    if (opts && opts.refWhiteNits) args.push('--ref-white', String(opts.refWhiteNits))
    if (opts && opts.maxCll) args.push('--max-cll', String(Math.round(opts.maxCll)))
    // 增益应用空间色域跟随输出色域（ST 2094-50 chromaticities_mode：
    // 0=sRGB/BT.709、1=P3、2=BT.2020 默认）。原先只透传 p3，BT.709 会被当默认 2020，
    // 导致元数据声明的增益应用空间与容器 colorprim 不一致。
    const attachPrimaries = (opts && (opts.primaries === 'p3' || opts.primaries === '709' || opts.primaries === 'srgb'))
      ? opts.primaries
      : '2020'
    if (attachPrimaries !== '2020') args.push('--primaries', attachPrimaries)
    // 基带传函：HLG 时逐帧 YMAX 按 HLG EOTF+OOTF 换算显示尼特（否则 HLG 基带会得到全 0 失效元数据）
    if (opts && opts.transfer === 'hlg') args.push('--transfer', 'hlg')
    if (opts && opts.scheme === 'uniform') {
      args.push('--scheme', 'uniform')
      args.push('--windows', String((opts.uniformWindows) || 3))
    }
    // scene 灵敏度 / 最小窗时长（仅 scene 有效；透传避免硬编码 0.4/0.5）
    if (opts && Number.isFinite(Number(opts.sceneThreshold)) && Number(opts.sceneThreshold) > 0) {
      args.push('--scene-threshold', String(Number(opts.sceneThreshold)))
    }
    if (opts && Number.isFinite(Number(opts.minWindowSec)) && Number(opts.minWindowSec) > 0) {
      args.push('--min-window-sec', String(Number(opts.minWindowSec)))
    }
    // 显式传 ffmpeg/ffprobe（打包后 cwd 是 resourcesPath，而 ffmpeg 在 app.asar.unpacked/backend/ffmpeg）
    args.push('--ffmpeg', videoConverter.FFMPEG)
    args.push('--ffprobe', videoConverter.FFPROBE)
    const proc = spawn(RUST_EXE, args, { cwd: MAIN_CWD, windowsHide: true })
    eclipsaProc = proc
    let stderr = ''
    if (proc.stdout && typeof proc.stdout.setEncoding === 'function') proc.stdout.setEncoding('utf8')
    if (proc.stderr && typeof proc.stderr.setEncoding === 'function') proc.stderr.setEncoding('utf8')
    const fail = (msg) => {
      eclipsaProc = null
      reject(new Error(String(msg || 'Eclipsa 附加失败').slice(-300)))
    }
    if (proc.stdout) proc.stdout.on('data', (d) => process.stdout.write('[eclipsa] ' + d))
    if (proc.stderr) proc.stderr.on('data', (d) => { stderr += d.toString(); process.stderr.write('[eclipsa] ' + d) })
    proc.on('error', (err) => fail(err && err.message))
    proc.on('close', (code) => {
      eclipsaProc = null
      if (code === 0) resolve()
      else fail(stderr || ('退出码 ' + code))
    })
  })
}

// 读取视频内嵌 HDR 元数据（mdcv/clli/CICP + ST 2094-50 动态元数据）→ JSON
// 供「Headroom 预览」面板与「HDR 编辑器」（P2）使用；spawn hdrconv read-hdr-meta。
ipcMain.handle('read-hdr-meta', async (_event, inputPath) => {
  if (!inputPath || !fs.existsSync(inputPath)) throw new Error('缺少输入视频')
  if (!RUST_EXE) throw new Error('未找到 hdrconv.exe（Rust 引擎），无法读取 HDR 元数据')
  return new Promise((resolve, reject) => {
    const args = ['read-hdr-meta', inputPath]
    if (videoConverter && videoConverter.FFMPEG) args.push('--ffmpeg', videoConverter.FFMPEG)
    if (videoConverter && videoConverter.FFPROBE) args.push('--ffprobe', videoConverter.FFPROBE)
    const proc = spawn(RUST_EXE, args, { cwd: MAIN_CWD, windowsHide: true })
    let stdout = ''
    let stderr = ''
    if (proc.stdout && typeof proc.stdout.setEncoding === 'function') proc.stdout.setEncoding('utf8')
    if (proc.stderr && typeof proc.stderr.setEncoding === 'function') proc.stderr.setEncoding('utf8')
    proc.stdout && proc.stdout.on('data', (d) => (stdout += d.toString()))
    proc.stderr && proc.stderr.on('data', (d) => (stderr += d.toString()))
    proc.on('error', (err) => reject(new Error(String(err && err.message || err).slice(-300))))
    proc.on('close', (code) => {
      if (code === 0) {
        try { resolve(JSON.parse(stdout)) } catch (e) { reject(new Error('read-hdr-meta 输出解析失败')) }
      } else {
        reject(new Error(String(stderr || ('退出码 ' + code)).slice(-300)))
      }
    })
  })
})

// ---------- Eclipsa 只分析（动态 2094-50 预览） ----------
let eclipsaAnalysisSeq = 0
let eclipsaAnalysisProc = null // 正在运行的 hdrconv analyze-eclipsa 子进程

/** 杀掉 Eclipsa 分析子进程（taskkill /T /F 杀整个进程树） */
function killEclipsaAnalysisProc() {
  const pid = eclipsaAnalysisProc && eclipsaAnalysisProc.pid
  eclipsaAnalysisProc = null
  eclipsaAnalysisSeq++
  if (pid) {
    try {
      spawn('taskkill', ['/PID', String(pid), '/T', '/F'], { windowsHide: true, stdio: 'ignore' })
    } catch (e) { /* ignore */ }
  }
}

/**
 * Eclipsa 只分析：spawn hdrconv.exe analyze-eclipsa，对「尚未导出的输入素材」按当前
 * 分窗策略预生成 ST 2094-50 窗口表（JSON），供预览端逐窗 headroom 渲染。
 * 参数与导出链路（attach-eclipsa）同源；新调用会取消仍在跑的旧分析（只保留最新）。
 */
ipcMain.handle('analyze-eclipsa-windows', async (_event, payload) => {
  const { inputPath, settings } = payload || {}
  if (!inputPath || !fs.existsSync(inputPath)) throw new Error('缺少输入视频')
  if (!RUST_EXE) throw new Error('未找到 hdrconv.exe（Rust 引擎），无法分析 Eclipsa 窗口')
  killEclipsaAnalysisProc()
  const seq = eclipsaAnalysisSeq
  const eo = (settings && settings.eclipsa) || {}
  const args = ['analyze-eclipsa', inputPath]
  if (settings && Number.isFinite(Number(settings.whiteNits)) && Number(settings.whiteNits) > 0) {
    args.push('--ref-white', String(Number(settings.whiteNits)))
  }
  if (eo.windowScheme === 'uniform') {
    args.push('--scheme', 'uniform')
    args.push('--windows', String(parseInt(eo.uniformWindows, 10) || 3))
  }
  if (eo && Number.isFinite(Number(eo.sceneThreshold)) && Number(eo.sceneThreshold) > 0) {
    args.push('--scene-threshold', String(Number(eo.sceneThreshold)))
  }
  if (eo && Number.isFinite(Number(eo.minWindowSec)) && Number(eo.minWindowSec) > 0) {
    args.push('--min-window-sec', String(Number(eo.minWindowSec)))
  }
  if (settings && settings.outputPrimaries === 'p3') args.push('--primaries', 'p3')
  // 源传函：auto（默认，按源 color_transfer 探测，SDR 位深归一）| pq | hlg | sdr
  const srcTf = settings && ['pq', 'hlg', 'sdr', 'auto'].indexOf(settings.transfer) >= 0 ? settings.transfer : 'auto'
  args.push('--transfer', srcTf)
  // SDR 源模拟 HDR 峰值（= 转换链路「峰值亮度」；SDR 白点 → 该峰值）
  if (settings && Number.isFinite(Number(settings.peakNits)) && Number(settings.peakNits) > 0) {
    args.push('--peak-nits', String(Math.round(Number(settings.peakNits))))
  }
  // 白点滚降：动态 2094-50 预览按与导出帧重建相同的 B 曲线估算 SDR 源亮度
  if (settings && Number.isFinite(Number(settings.rolloff))) {
    args.push('--rolloff', String(Math.max(0, Math.min(1, Number(settings.rolloff)))))
  }
  // SDR 源模拟亮度域伽马（与导出视频帧重建 settings.imageGamma 同式；缺省 1.0）
  if (settings && Number.isFinite(Number(settings.imageGamma))) {
    args.push('--image-gamma', String(Math.max(0.1, Math.min(2, Number(settings.imageGamma)))))
  }
  args.push('--ffmpeg', videoConverter.FFMPEG)
  args.push('--ffprobe', videoConverter.FFPROBE)
  const proc = spawn(RUST_EXE, args, { cwd: MAIN_CWD, windowsHide: true })
  eclipsaAnalysisProc = proc
  let stdout = ''
  let stderr = ''
  if (proc.stdout && typeof proc.stdout.setEncoding === 'function') proc.stdout.setEncoding('utf8')
  if (proc.stderr && typeof proc.stderr.setEncoding === 'function') proc.stderr.setEncoding('utf8')
  proc.stdout && proc.stdout.on('data', (d) => (stdout += d.toString()))
  proc.stderr && proc.stderr.on('data', (d) => (stderr += d.toString()))
  return new Promise((resolve, reject) => {
    proc.on('error', (err) => {
      if (seq !== eclipsaAnalysisSeq) { reject(new Error('分析已取消')); return }
      eclipsaAnalysisProc = null
      reject(new Error(String(err && err.message || err).slice(-300)))
    })
    proc.on('close', (code) => {
      if (seq !== eclipsaAnalysisSeq) { reject(new Error('分析已取消（参数已变更）')); return }
      eclipsaAnalysisProc = null
      if (code === 0) {
        try { resolve(JSON.parse(stdout)) } catch (e) { reject(new Error('analyze-eclipsa 输出解析失败')) }
      } else {
        reject(new Error(String(stderr || ('退出码 ' + code)).slice(-300)))
      }
    })
  })
})

// 选择输入视频
ipcMain.handle('select-input-video', async () => {
  const { canceled, filePaths } = await dialog.showOpenDialog({
    title: '选择输入视频',
    properties: ['openFile'],
    filters: [{ name: 'Videos', extensions: ['mp4', 'mkv', 'mov', 'avi', 'webm', 'm4v', 'ts', 'mts'] }]
  })
  if (canceled) return null
  return filePaths[0]
})

// 选择 HDR 视频导出路径
ipcMain.handle('select-output-video', async (_event, defaultPath) => {
  const { canceled, filePath } = await dialog.showSaveDialog({
    title: '选择 HDR 视频导出路径',
    defaultPath: defaultPath || 'hdr_output.mp4',
    filters: [{ name: 'MP4 (HDR10)', extensions: ['mp4'] }]
  })
  if (canceled) return null
  return filePath
})

// 探测视频信息（时长/帧率/分辨率/音频）
ipcMain.handle('probe-video', async (_event, inputPath) => {
  if (!inputPath) throw new Error('缺少输入视频')
  return videoConverter.probeVideo(inputPath)
})

// 视频转换：固定「逐帧单层色调映射」（transform，与图片 HDR PNG/JPEG 直接转链路同式，
// 视频产物为 HDR10 元数据，不内嵌 ICC；「转换方式」参数已移除，2026，旧逐帧增益图已清理）。
// settings.format === 'eclipsa'（路径1）：主流程仍输出 HDR10 到临时文件，收尾 spawn
// hdrconv.exe attach-eclipsa 后处理（与后端解码无关，独立后处理）。
ipcMain.handle('convert-video', async (event, payload) => {
  const { inputPath, outputPath, settings } = payload || {}
  if (!inputPath) throw new Error('缺少输入视频')
  const sender = event.sender
  const emitProgress = (value, message) => {
    if (!currentVideoCanceled) sender.send('video-progress', { value, message })
  }
  currentVideoCanceled = false
  killEclipsaAnalysisProc() // 转换启动时终止未完成的动态 2094-50 分析（尊重新流程）
  const wantEclipsa = !!(settings && settings.format === 'eclipsa')
  // Eclipsa 需要先产出 HDR10 临时文件再后处理；普通模式直接写目标输出
  const hdr10Out = wantEclipsa ? outputPath.replace(/\.[^.]+$/, '') + '_hdr10_tmp.mp4' : outputPath
  try {
    // 逐帧单层色调映射（Rust 引擎 /video-frame mode=transform；Eclipsa 时 video_converter 内锁定 PQ/BT.2020）
    await ensureBackend()
    const result = await videoConverter.convertVideoDirect(
      inputPath, hdr10Out, settings || {}, { backendPort }, emitProgress
    )
    if (!wantEclipsa) {
      // encoder 必须回传：它是**实际生效**的编码器（nvenc 不可用时会降级到 x265）。
      // 原先这里丢掉了它，前端 video.html 的 `r.encoder || currentEncoder()` 永远走 fallback，
      // 于是界面显示的是"请求的编码器"而不是"真正用上的编码器"。
      return { success: true, outputPath: hdr10Out, info: result.info, encoder: result.encoder }
    }
    // —— Eclipsa 后处理（路径1，与引擎解耦）——
    emitProgress(0.95, '正在附加 ST 2094-50 动态元数据（Eclipsa）…')
    const eo = (settings && settings.eclipsa) || {}
    const white = (settings && settings.whiteNits) || 203
    const peak = (settings && settings.peakNits) || 500
    try {
      await runHdrconvAttachEclipsa(hdr10Out, outputPath, {
        refWhiteNits: white,
        maxCll: peak,
        primaries: (settings && settings.outputPrimaries === 'p3') ? 'p3' : '2020',
        transfer: (settings && settings.outputTransfer === 'hlg') ? 'hlg' : 'pq',
        scheme: eo.windowScheme || 'scene',
        uniformWindows: parseInt(eo.uniformWindows, 10) || 3,
        sceneThreshold: parseFloat(eo.sceneThreshold),
        minWindowSec: parseFloat(eo.minWindowSec)
      }, emitProgress)
      try { fs.unlinkSync(hdr10Out) } catch (e) { /* ignore */ }
      return { success: true, outputPath, info: Object.assign({}, result.info, { format: 'eclipsa' }), encoder: result.encoder }
    } catch (err) {
      // Eclipsa 附加失败 → 回退 HDR10（临时文件转正）
      console.warn('[video] Eclipsa 附加失败，回退 HDR10: ' + ((err && err.message) || err))
      try { fs.renameSync(hdr10Out, outputPath) } catch (e2) {
        try { fs.copyFileSync(hdr10Out, outputPath) } catch (e3) { /* ignore */ }
      }
      return { success: true, outputPath, info: Object.assign({}, result.info, { format: 'hdr10', eclipsaFailed: true }), encoder: result.encoder }
    }
  } catch (err) {
    if (currentVideoCanceled) return { success: false, canceled: true, message: '已取消' }
    throw err
  } finally {
    currentVideoCanceled = false
  }
})

// 取消当前视频转换
ipcMain.handle('cancel-video', async () => {
  currentVideoCanceled = true
  videoConverter.cancelAllFFmpeg()
  killEclipsaProc()
  killEclipsaAnalysisProc()
  return { ok: true }
})

// 提取源视频首帧 → JPEG data URL（源视频首帧预览）
ipcMain.handle('extract-video-first-frame', async (_event, inputPath) => {
  if (!inputPath) throw new Error('缺少视频')
  return videoConverter.extractFirstFrame(inputPath)
})

// ---------- 生命周期 ----------
// 全局兜底：未捕获异常不应让整个应用崩溃（如管道写竞争等偶发错误）。
// 记录日志并继续运行；具体转换错误已由各 handler 的 promise 链捕获并返回给前端。
process.on('uncaughtException', (err) => {
  console.error('[uncaughtException]', err && err.stack ? err.stack : err)
})
process.on('unhandledRejection', (reason) => {
  console.error('[unhandledRejection]', reason && reason.stack ? reason.stack : reason)
})

// 单实例锁：重复启动 portable exe 时，第二实例直接退出，避免多个 Electron + 多个后端并存
const gotTheLock = app.requestSingleInstanceLock()
if (!gotTheLock) {
  app.quit()
} else {
  app.on('second-instance', () => {
    const win = BrowserWindow.getAllWindows()[0]
    if (win) {
      if (win.isMinimized()) win.restore()
      win.focus()
    }
  })

  app.whenReady().then(async () => {
    // 先清理历史遗留的孤儿后端（阻塞完成，避免误杀本实例随后拉起的后端）
    await sweepOrphanBackends()
    createWindow()
    // 预热后端（不阻塞窗口）：让首帧 / 拖动进度条预览在用户操作时即时可用，避免冷启动等待
    ensureBackend().catch(() => { /* 预热失败不阻塞，首次操作会重试 */ })
  })

  app.on('window-all-closed', () => {
    app.quit()
  })

  app.on('activate', () => {
    if (BrowserWindow.getAllWindows().length === 0) createWindow()
  })

  app.on('will-quit', () => {
    videoConverter.cancelAllFFmpeg()
    killEclipsaProc()
    if (backendProcess) {
      const pid = backendProcess.pid
      backendProcess = null
      backendPort = null
      backendStarting = null
      if (pid) {
        // 用 taskkill /T /F 杀整个进程树：child.kill() 在 Windows 上对 java 不可靠（可能只杀启动器壳）
        try {
          spawn('taskkill', ['/PID', String(pid), '/T', '/F'], { windowsHide: true, stdio: 'ignore' })
        } catch (e) { /* ignore */ }
      }
    }
  })
}
