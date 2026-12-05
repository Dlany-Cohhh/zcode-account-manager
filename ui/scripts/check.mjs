// 前端静态检查（`npm run typecheck`）。
//
// 本项目是纯 JS + Vue SFC，没有 TS；`vite build` 只做打包，查不出下面这几类问题，
// 而它们都真出过事：命令名/参数名与 Rust 对不上、i18n 缺 key、中英表不同步、
// 模板引用了 <script setup> 里不存在的变量、后端发了事件没人监听、把中文写死在组件里、
// 绕开 formatTime/formatUnits 直接调 toLocaleString。
// 规则对应 AGENTS.md「界面文案（i18n）」「验证基线」两节；全绿才算通过。

import { spawnSync } from 'node:child_process'
import { readFileSync, readdirSync } from 'node:fs'
import { dirname, join, relative } from 'node:path'
import { fileURLToPath } from 'node:url'
import { compileScript, compileTemplate, parse } from 'vue/compiler-sfc'

const uiRoot = join(dirname(fileURLToPath(import.meta.url)), '..')
const projectRoot = join(uiRoot, '..')
const read = (path) => readFileSync(path, 'utf8')
const rel = (path) => relative(projectRoot, path).replace(/\\/g, '/')

function walk(dir) {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const full = join(dir, entry.name)
    return entry.isDirectory() ? walk(full) : [full]
  })
}

const problems = []
const fail = (file, line, message) => problems.push(`${file}${line ? ':' + line : ''}  ${message}`)

// ---------------------------------------------------------------------------
// 1) 语法：.js 用 node --check，.vue 用 Vue 编译器
// ---------------------------------------------------------------------------

const sourceFiles = walk(join(uiRoot, 'src')).filter((file) => /\.(vue|js)$/.test(file))
const sources = new Map(sourceFiles.map((file) => [rel(file), read(file)]))

/** 模板里可以直接用的全局名（Vue 内建 + JS 全局）；其余引用必须在 <script setup> 里有定义 */
const TEMPLATE_GLOBALS = new Set([
  '$event', '$attrs', '$slots', '$emit', '$refs', '$el', '$nextTick', '$forceUpdate', '$parent', '$root',
  '$props', '$data', '$options', '$style', '$t', '$store', '$router', '$route',
  'Math', 'JSON', 'String', 'Number', 'Array', 'Object', 'Boolean', 'Date', 'console', 'parseInt',
  'parseFloat', 'isNaN', 'Infinity', 'NaN', 'undefined', 'window', 'document', 'navigator',
])

for (const [file, source] of sources) {
  if (file.endsWith('.js')) {
    const result = spawnSync(process.execPath, ['--check', join(projectRoot, file)], { encoding: 'utf8' })
    if (result.status !== 0) fail(file, 0, `语法错误：${(result.stderr || '').split('\n').filter(Boolean).slice(-6).join(' | ')}`)
    continue
  }
  const { descriptor, errors } = parse(source, { filename: file })
  for (const error of errors) fail(file, 0, `SFC 解析失败：${error.message || error}`)
  let bindings = {}
  if (descriptor.scriptSetup || descriptor.script) {
    try {
      bindings = compileScript(descriptor, { id: 'check' }).bindings || {}
    } catch (error) {
      fail(file, 0, `<script> 编译失败：${error.message || error}`)
    }
  }
  if (!descriptor.template) continue
  const compiled = compileTemplate({
    source: descriptor.template.content,
    filename: file,
    id: 'check',
    compilerOptions: { bindingMetadata: bindings },
  })
  for (const error of compiled.errors) fail(file, 0, `模板编译失败：${error.message || error}`)
  // 不在 bindings 里的引用会被编译成 _ctx.xxx：本项目只用 <script setup>，那就是没定义
  const used = new Set([...compiled.code.matchAll(/_ctx\.([A-Za-z_$][\w$]*)/g)].map((match) => match[1]))
  for (const name of used) {
    if (!TEMPLATE_GLOBALS.has(name)) fail(file, 0, `模板引用了 <script setup> 里没有定义的「${name}」`)
  }
}

// ---------------------------------------------------------------------------
// 2) 契约：invoke 的命令/参数 ↔ Rust 命令与注册表；事件 emit ↔ listen
// ---------------------------------------------------------------------------

const toCamel = (snake) => snake.replace(/_([a-z0-9])/g, (_, character) => character.toUpperCase())

/** 按顶层逗号切分参数表（忽略 <> () [] 内部的逗号） */
function splitTopLevel(text) {
  const parts = []
  let depth = 0
  let current = ''
  for (const character of text) {
    if ('<(['.includes(character)) depth++
    else if ('>)]'.includes(character)) depth = Math.max(0, depth - 1)
    if (character === ',' && depth === 0) {
      parts.push(current)
      current = ''
    } else current += character
  }
  if (current.trim()) parts.push(current)
  return parts.map((part) => part.trim()).filter(Boolean)
}

/**
 * 从 `openIndex` 起读出一段括号配平的文本，括号嵌套归零即止。
 * `stopAtComma`：顶层的 `,` / `)` 也作为结束（用于读取单个实参）。
 */
function balanced(source, openIndex, stopAtComma) {
  let depth = 0
  for (let index = openIndex; index < source.length; index++) {
    const character = source[index]
    if ('{[('.includes(character)) depth++
    else if ('}])'.includes(character)) {
      depth--
      if (depth <= 0) return source.slice(openIndex, index + (stopAtComma ? 1 : 0))
    } else if (stopAtComma && depth === 0 && (character === ',' || character === ')')) {
      return source.slice(openIndex, index)
    }
  }
  return source.slice(openIndex)
}

const lineOf = (source, index) => source.slice(0, index).split('\n').length

const shellDir = join(projectRoot, 'src-tauri/src')
const commandsSource = read(join(shellDir, 'commands.rs'))
// 事件可能从任何外壳模块发出（commands / main / scheduler …），全部纳入核对
const shellSources = readdirSync(shellDir)
  .filter((name) => name.endsWith('.rs'))
  .map((name) => ({ file: `src-tauri/src/${name}`, source: read(join(shellDir, name)) }))
const shellSource = shellSources.map((entry) => entry.source).join('\n')
const commands = new Map()
for (const match of commandsSource.matchAll(/#\[tauri::command\]\s*(?:pub\s+)?(?:async\s+)?fn\s+(\w+)\s*\(/g)) {
  const params = splitTopLevel(balanced(commandsSource, match.index + match[0].length, false))
    .map((param) => toCamel(param.split(':')[0].trim().replace(/^mut\s+/, '')))
    .filter((name) => name && !['app', 'state', 'window'].includes(name))
  commands.set(match[1], params)
}
const registered = new Set()
const handlerBlock = shellSource.match(/generate_handler!\[([\s\S]*?)\]/)
if (handlerBlock) {
  for (const name of handlerBlock[1].split(',')) {
    if (name.trim()) registered.add(name.trim().replace(/^commands::/, ''))
  }
} else fail('src-tauri/src/main.rs', 0, '找不到 generate_handler! 列表')

/** 去掉注释，避免注释里的示例被当成真实调用 */
const stripComments = (text) => text.replace(/<!--[^\n]*?-->|\/\*[\s\S]*?\*\/|(^|[^:'"`])\/\/[^\n]*/g, '$1')

const invoked = new Map()
const listened = new Map()
for (const [file, source] of sources) {
  const code = stripComments(source)
  // 经变量调用的命令（如 gatewayAction(action)）看不到调用点：代码里只要出现与 Rust 命令同名的字符串，就要求它已注册
  for (const match of code.matchAll(/(['"`])([a-z][a-z0-9_]+)\1/g)) {
    if (commands.has(match[2]) && !registered.has(match[2])) fail(file, lineOf(code, match.index), `命令 ${match[2]} 没有注册进 generate_handler!`)
  }
  for (const match of code.matchAll(/(?:^|[^\w$])(?:call|run)\(\s*['"`]([a-z0-9_]+)['"`]\s*(,)?/g)) {
    const args = match[2] ? balanced(code, match.index + match[0].length, true).trim() : ''
    const keys = args.startsWith('{')
      ? splitTopLevel(args.slice(1, -1)).map((part) => part.split(':')[0].trim().replace(/^['"]|['"]$/g, ''))
      : []
    const entry = { file, line: lineOf(code, match.index), keys, dynamic: args && !args.startsWith('{') }
    if (!invoked.has(match[1])) invoked.set(match[1], [])
    invoked.get(match[1]).push(entry)
  }
  for (const match of code.matchAll(/\bon\(\s*'([^']+)'/g)) {
    if (!listened.has(match[1])) listened.set(match[1], [])
    listened.get(match[1]).push(`${file}:${lineOf(code, match.index)}`)
  }
}

for (const [command, sites] of [...invoked].sort()) {
  const params = commands.get(command)
  if (!params) {
    for (const site of sites) fail(site.file, site.line, `调用了不存在的命令 ${command}`)
    continue
  }
  if (!registered.has(command)) fail('src-tauri/src/commands.rs', 0, `命令 ${command} 没有注册进 generate_handler!`)
  for (const site of sites) {
    if (site.dynamic) fail(site.file, site.line, `${command} 的实参不是对象字面量，无法静态核对参数名`)
    for (const key of site.keys) {
      if (key.startsWith('...')) continue
      if (!params.includes(key)) fail(site.file, site.line, `${command} 没有参数「${key}」（Rust 侧：${params.join(', ') || '无'}）`)
    }
  }
}

const emitted = new Map()
for (const { file, source } of shellSources) {
  for (const match of source.matchAll(/emit(?:\s*<[^>]*>)?\(\s*"([^"]+)"/g)) {
    if (!emitted.has(match[1])) emitted.set(match[1], [])
    emitted.get(match[1]).push({ file, line: lineOf(source, match.index) })
  }
}
for (const [event, sites] of [...emitted].sort()) {
  if (!listened.has(event)) fail(sites[0].file, sites[0].line, `后端发出事件 ${event}，但前端没有监听`)
}
for (const [event, sites] of [...listened].sort()) {
  if (!emitted.has(event)) fail(sites[0], 0, `前端监听了后端从不发出的 ${event}`)
}

// ---------------------------------------------------------------------------
// 3) i18n：中英表对齐、t() 的 key 必须存在、不许把中文写死在组件里、不许绕开格式化函数
// ---------------------------------------------------------------------------

const i18nFile = 'ui/src/i18n.js'
const i18nSource = sources.get(i18nFile) || ''
function tableEntries(name) {
  const start = i18nSource.search(new RegExp(`const ${name} = \\{`))
  const open = i18nSource.indexOf('{', start)
  let depth = 0
  let end = open
  for (; end < i18nSource.length; end++) {
    if (i18nSource[end] === '{') depth++
    else if (i18nSource[end] === '}' && --depth === 0) break
  }
  const body = i18nSource.slice(open, end)
  return [...body.matchAll(/^\s*'([A-Za-z0-9_.]+)':/gm)].map((match) => ({ key: match[1], line: lineOf(i18nSource, open + match.index) }))
}
const zh = tableEntries('zh')
const en = tableEntries('en')
const zhKeys = new Set(zh.map((entry) => entry.key))
const enKeys = new Set(en.map((entry) => entry.key))
const duplicates = (entries) => entries.filter((entry, index) => entries.findIndex((other) => other.key === entry.key) !== index)
for (const [name, entries] of [['zh', zh], ['en', en]]) {
  for (const entry of duplicates(entries)) fail(i18nFile, entry.line, `${name} 表里 key 重复：${entry.key}`)
  if (!entries.length) fail(i18nFile, 0, `读不到 ${name} 词表`)
}
for (const entry of zh) if (!enKeys.has(entry.key)) fail(i18nFile, entry.line, `zh 有、en 缺：${entry.key}`)
for (const entry of en) if (!zhKeys.has(entry.key)) fail(i18nFile, entry.line, `en 有、zh 缺：${entry.key}`)

/** 动态拼出来的 key 前缀：逐个核对前缀下两表都有条目 */
const DYNAMIC_PREFIXES = ['period.', 'status.']
for (const [file, source] of sources) {
  if (file === i18nFile) continue
  const code = stripComments(source)
  for (const match of code.matchAll(/\bt\(\s*(['"`])([^'"`]+)\1/g)) {
    const key = match[2]
    const missing = [zhKeys.has(key) ? null : 'zh', enKeys.has(key) ? null : 'en'].filter(Boolean)
    if (missing.length) fail(file, lineOf(code, match.index), `t('${key}') 在 ${missing.join('/')} 表里不存在`)
  }
  for (const match of code.matchAll(/\bt\(\s*`([a-z]+\.)\$\{/g)) {
    if (!DYNAMIC_PREFIXES.includes(match[1])) fail(file, lineOf(code, match.index), `动态 key 前缀「${match[1]}」没有登记，无法核对`)
  }
  // api.js 是浏览器预览用的假数据，账号名/活动名属于上游数据，不算界面文案
  if (file !== 'ui/src/api.js') {
    const lines = code.split('\n')
    lines.forEach((line, index) => {
      if (/[\u4e00-\u9fff]/.test(line)) fail(file, index + 1, '界面文案写死了中文，应走 t(\'key\')')
    })
  }
  if (file !== i18nFile) {
    for (const match of code.matchAll(/\.toLocale(?:Date|Time)?String\(/g)) {
      fail(file, lineOf(code, match.index), '不要直接调 toLocaleString：时间用 formatTime/formatDate，数字用 formatUnits')
    }
  }
}
for (const prefix of DYNAMIC_PREFIXES) {
  if (![...zhKeys].some((key) => key.startsWith(prefix))) fail(i18nFile, 0, `动态 key 前缀「${prefix}」下没有任何条目`)
}

// ---------------------------------------------------------------------------
// 4) store.run() 的成功/失败契约：unit 命令的成功不能被当成失败
// ---------------------------------------------------------------------------
// 后端返回 unit 的命令（account_remove / gateway_key_delete / gateway_stop …）经 IPC
// 会变成 null。若 run() 原样透出，调用方的 `if (r !== null)` / `if (r)` 就会把「删除成功」
// 判成失败，表现为点了删除却没刷新界面（真出过事）。契约：成功一定返回非 null。
const storeSource = sources.get('ui/src/store.js') || ''
const runMatch = storeSource.match(/async\s+run\s*\([^)]*\)\s*\{/)
if (!runMatch) {
  fail('ui/src/store.js', 0, '找不到 store.js 的 run() 方法，无法核对成功/失败契约')
} else {
  const runOpen = storeSource.indexOf('{', runMatch.index)
  const runBody = balanced(storeSource, runOpen, false)
  if (!/\?\s*true\s*:/.test(runBody)) {
    fail('ui/src/store.js', lineOf(storeSource, runOpen), 'run() 必须把成功时的 null/undefined 归一成 true（return result === null || result === undefined ? true : result），否则 unit 命令的成功会被当成失败')
  }
}

// ---------------------------------------------------------------------------
// 结果
// ---------------------------------------------------------------------------

if (problems.length) {
  console.error(`前端静态检查未通过（${problems.length} 处）：`)
  for (const problem of problems) console.error('  ' + problem)
  process.exit(1)
}
console.log(`前端静态检查通过：${sourceFiles.length} 个文件，${invoked.size} 个命令，${listened.size} 个事件，中英各 ${zh.length} 个 key`)
