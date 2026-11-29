#!/usr/bin/env node
/**
 * 构建并打包 collectors/<id>/ 下的本机采集 WASM 插件为
 * `{pack.id}-{version}-wasm32-unknown-unknown.zip` + `.sha256`。
 *
 * 用法：
 *   node scripts/build.mjs                  # 构建全部采集插件
 *   node scripts/build.mjs antigravity      # 仅构建指定插件
 *   node scripts/build.mjs --skip-build     # 不重编，直接打包已有产物
 *   node scripts/build.mjs --check-only     # 仅校验清单与图标
 */

import { execFileSync } from 'node:child_process'
import { createHash, createPrivateKey, sign } from 'node:crypto'
import { existsSync, lstatSync, mkdirSync, readdirSync, readFileSync, realpathSync, writeFileSync } from 'node:fs'
import { dirname, extname, isAbsolute, join, relative, resolve } from 'node:path'
import process from 'node:process'
import { fileURLToPath } from 'node:url'
import { zip } from './zip.mjs'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const COLLECTORS_DIR = join(ROOT, 'collectors')
const TARGET = 'wasm32-unknown-unknown'
const ALLOWED_CAPABILITIES = new Set([
  'collector.fs.v1',
  'collector.sqlite.v1',
  'clock.v1',
  'runtime.platform.v1',
])

function sha256(bytes) {
  return createHash('sha256').update(bytes).digest('hex')
}

function collectIcons(source, directory) {
  if (directory == null) return []
  if (typeof directory !== 'string' || !directory || isAbsolute(directory) || /[\\:\0]/.test(directory)
    || directory.split('/').some(part => !part || part === '.' || part === '..')) {
    throw new Error('pack.json 的 icons 必须是包内相对目录')
  }
  const root = realpathSync(source)
  const folder = join(root, directory)
  if (!existsSync(folder) || !lstatSync(folder).isDirectory()) {
    throw new Error(`插件声明的图标目录不存在：${directory}`)
  }
  const location = relative(root, realpathSync(folder))
  if (isAbsolute(location) || location.split(/[\\/]/).includes('..')) {
    throw new Error('图标目录不能指向插件目录之外')
  }
  const exts = new Set(['.png', '.webp', '.jpg', '.jpeg', '.svg'])
  const files = []
  for (const item of readdirSync(folder, { withFileTypes: true })) {
    const full = join(folder, item.name)
    if (item.isSymbolicLink() || /[\\:\0]/.test(item.name)) {
      throw new Error('图标目录不能包含符号链接或非法文件名')
    }
    if (item.isFile() && exts.has(extname(item.name).toLowerCase())) {
      const size = lstatSync(full).size
      if (size === 0 || size > 2 * 1024 * 1024) {
        throw new Error(`图标不能为空或超过 2 MiB：${item.name}`)
      }
      files.push([relative(root, full).split('\\').join('/'), readFileSync(full)])
    }
  }
  if (!files.length) throw new Error('图标目录下缺少可显示的图片')
  return files.sort(([a], [b]) => a.localeCompare(b))
}

function loadSigningKey() {
  if (process.env.AGENT2API_WASM_SIGNING_KEY) {
    const key = createPrivateKey(readFileSync(process.env.AGENT2API_WASM_SIGNING_KEY))
    const keyId = process.env.AGENT2API_WASM_SIGNING_KEY_ID
    if (!keyId) throw new Error('签名必须指定 AGENT2API_WASM_SIGNING_KEY_ID')
    return { key, keyId }
  }
  if (process.env.AGENT2API_PLUGIN_KEY) {
    const raw = process.env.AGENT2API_PLUGIN_KEY.trim()
    const parsed = raw.startsWith('{') ? JSON.parse(raw) : JSON.parse(readFileSync(resolve(raw), 'utf8'))
    const keyId = String(parsed.keyId || parsed.key_id || '').trim()
    const pem = String(parsed.privateKeyPem || '').trim()
    if (!keyId || !pem) throw new Error('签名密钥缺少 keyId 或 privateKeyPem')
    return { key: createPrivateKey(pem), keyId }
  }
  return null
}

function buildOne(dirName, options, signingKey) {
  if (!/^[a-z][a-z0-9-]*$/.test(dirName)) throw new Error(`插件目录名称无效：${dirName}`)
  const source = join(COLLECTORS_DIR, dirName)
  if (!existsSync(source) || !lstatSync(source).isDirectory()) {
    throw new Error(`找不到采集插件目录：collectors/${dirName}`)
  }
  if (existsSync(join(source, 'ui'))) {
    throw new Error(`${dirName}: 本机采集插件禁止包含 ui/ 目录`)
  }

  const manifest = JSON.parse(readFileSync(join(source, 'pack.json'), 'utf8'))
  const wasmBytesRaw = readFileSync(join(source, 'wasm.json'))
  const wasmManifest = JSON.parse(wasmBytesRaw.toString('utf8'))

  const expectedId = `agent2api-collector-${dirName}`
  if (manifest.id !== expectedId) {
    throw new Error(`${dirName}: pack.json id (${manifest.id}) 必须等于 ${expectedId}`)
  }
  if (manifest.category !== 'local_collector' || manifest.protocol !== 1) {
    throw new Error(`${dirName}: pack.json 必须声明 category=local_collector 且 protocol=1`)
  }
  if (manifest.collector?.id !== dirName) {
    throw new Error(`${dirName}: collector.id (${manifest.collector?.id}) 必须与目录名一致`)
  }
  const entry = manifest.entry?.[TARGET]
  if (!entry || entry.includes('..') || entry.includes(':') || entry.startsWith('/') || entry.includes('\\')) {
    throw new Error(`${dirName}: entry.${TARGET} 无效`)
  }
  if (wasmManifest.abi !== 1) throw new Error(`${dirName}: wasm.json abi 必须为 1`)
  for (const cap of wasmManifest.requires || []) {
    if (!ALLOWED_CAPABILITIES.has(cap)) {
      throw new Error(`${dirName}: 本机采集插件禁止申请权限 ${cap}`)
    }
  }
  if (!Array.isArray(wasmManifest.allowed_roots) || wasmManifest.allowed_roots.length === 0) {
    throw new Error(`${dirName}: wasm.json 必须声明至少一条 allowed_roots`)
  }

  const icons = collectIcons(source, manifest.icons)
  if (options.checkOnly) {
    console.log(`[check-ok] ${dirName} (${manifest.id} v${manifest.version})`)
    return
  }

  const crate = `agent2api-collector-${dirName}`
  if (!options.skipBuild) {
    const args = ['build', '--manifest-path', join(ROOT, 'Cargo.toml'), '-p', crate, '--target', TARGET, '--release']
    if (options.locked) args.push('--locked')
    execFileSync('cargo', args, { cwd: ROOT, stdio: 'inherit' })
  }

  const targetDir = process.env.CARGO_TARGET_DIR ? resolve(ROOT, process.env.CARGO_TARGET_DIR) : join(ROOT, 'target')
  const wasmFile = join(targetDir, TARGET, 'release', `${crate.replaceAll('-', '_')}.wasm`)
  const moduleBytes = readFileSync(wasmFile)
  if (!moduleBytes.subarray(0, 8).equals(Buffer.from([0, 97, 115, 109, 1, 0, 0, 0]))) {
    throw new Error(`${dirName}: 编译产物不是有效的 Wasm 模块`)
  }

  if (signingKey) {
    const payload = `agent2api-collector-v1\nid=${manifest.id}\nversion=${manifest.version}\nprotocol=${manifest.protocol}\ncollector=${manifest.collector.id}\ntarget=${TARGET}\nbinary=${sha256(moduleBytes)}\nwasm=${sha256(wasmBytesRaw)}\n`
    manifest.signature = {
      algorithm: 'ed25519',
      keyId: signingKey.keyId,
      target: TARGET,
      value: sign(null, Buffer.from(payload, 'utf8'), signingKey.key).toString('base64'),
    }
  } else {
    delete manifest.signature
  }

  const outDir = process.env.AGENT2API_WASM_OUTPUT_DIR
    ? resolve(ROOT, process.env.AGENT2API_WASM_OUTPUT_DIR)
    : join(ROOT, 'dist')
  mkdirSync(outDir, { recursive: true })
  const zipName = `${manifest.id}-${manifest.version}-${TARGET}.zip`
  const outPath = join(outDir, zipName)
  const zipBytes = zip([
    ['pack.json', Buffer.from(`${JSON.stringify(manifest, null, 2)}\n`, 'utf8')],
    ['wasm.json', wasmBytesRaw],
    [entry, moduleBytes],
    ...icons,
  ])
  writeFileSync(outPath, zipBytes)
  const digest = sha256(zipBytes)
  writeFileSync(`${outPath}.sha256`, `${digest}  ${zipName}\n`, 'utf8')
  console.log(`[ok] ${zipName} (${zipBytes.length} 字节, sha256=${digest.slice(0, 12)}..., ${manifest.signature ? '已签名' : '本地未签名'})`)
}

const args = process.argv.slice(2)
const options = { skipBuild: false, checkOnly: false, locked: false, targets: [] }
for (const arg of args) {
  if (arg === '--skip-build') options.skipBuild = true
  else if (arg === '--check-only') options.checkOnly = true
  else if (arg === '--locked') options.locked = true
  else if (arg.startsWith('--')) throw new Error(`未知参数：${arg}`)
  else options.targets.push(arg)
}

const signingKey = loadSigningKey()
const targets = options.targets.length > 0
  ? options.targets
  : readdirSync(COLLECTORS_DIR, { withFileTypes: true })
      .filter(d => d.isDirectory())
      .map(d => d.name)
      .sort()

if (targets.length === 0) throw new Error('collectors/ 下没有可构建的本机采集插件')
for (const name of targets) buildOne(name, options, signingKey)
