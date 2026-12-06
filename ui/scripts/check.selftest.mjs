// check.mjs 的自测：往临时副本里逐个注入已知类别的 bug，确认静态检查都能抓住。
// 用法：npm run typecheck:selftest（改动 check.mjs 之后必须跑）
//
// 只动临时副本：把 ui/src、check.mjs、Rust 外壳 src-tauri/src 下的全部 .rs 复制到系统临时目录，
// node_modules 用目录联接指回本仓库（不复制）。每注入一处就跑一次 check.mjs，再还原。
// 注入点找不到时直接判失败——说明源码改了，这里的前后文要跟着更新，不能悄悄跳过。

import { spawnSync } from 'node:child_process'
import { cpSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, rmdirSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const uiRoot = join(dirname(fileURLToPath(import.meta.url)), '..')
const projectRoot = join(uiRoot, '..')

const copyRoot = mkdtempSync(join(tmpdir(), 'zs-check-selftest-'))
const copyUi = join(copyRoot, 'ui')
const copyScripts = join(copyUi, 'scripts')
const copyShell = join(copyRoot, 'src-tauri/src')
const sourceCheck = join(uiRoot, 'scripts', 'check.mjs')
const copyCheck = join(copyScripts, 'check.mjs')
const nodeModulesLink = join(copyUi, 'node_modules')
let linked = false

// [名称, 文件（相对副本根目录）, 原文, 替换成, 期望在输出里看到的提示]
const mutations = [
  ['命令名写错', 'ui/src/store.js', "call('app_info')", "call('app_inf')", '调用了不存在的命令 app_inf'],
  ['参数名写错', 'ui/src/views/Settings.vue', '{ enable: !autostart.value }', '{ enabled: !autostart.value }', 'autostart_set 没有参数「enabled」'],
  ['后端事件没人监听', 'ui/src/store.js', "on('quota:error', (e) => this.onQuotaError(e.payload))", '', '后端发出事件 quota:error，但前端没有监听'],
  // activity:new 只在 scheduler.rs 里发出：确认事件核对覆盖到了 commands.rs / main.rs 之外的模块
  ['其它模块发出的事件没人监听', 'ui/src/store.js', "on('activity:new', (e) => this.onActivityNew(e.payload))", '', '后端发出事件 activity:new，但前端没有监听'],
  ['监听了不存在的事件', 'ui/src/store.js', "on('quota:updated'", "on('quota:updatedX'", '前端监听了后端从不发出的 quota:updatedX'],
  ['i18n key 不存在', 'ui/src/views/Accounts.vue', "t('accounts.search')", "t('accounts.searchX')", "t('accounts.searchX') 在 zh/en 表里不存在"],
  ['zh 有 en 缺', 'ui/src/i18n.js', "'common.cancel': '取消',", "'common.cancel': '取消',\n  'only.zh': 'x',", 'zh 有、en 缺：only.zh'],
  ['模板引用未定义变量', 'ui/src/views/Dashboard.vue', "{{ t('stat.todayUsed') }}", '{{ statTodayUsed }}', '没有定义的「statTodayUsed」'],
  ['组件里写死中文', 'ui/src/views/About.vue', "{{ t('about.dataDir') }}", "{{ t('about.dataDir') }}你好", '界面文案写死了中文'],
  ['绕开格式化函数', 'ui/src/views/Usage.vue', 'formatUnits(n)', 'n.toLocaleString()', '不要直接调 toLocaleString'],
  ['模板语法错误', 'ui/src/views/About.vue', '{{ version }}', '{{ version', '模板编译失败'],
  ['脚本语法错误', 'ui/src/store.js', 'export const useAppStore', 'export let let useAppStore', '语法错误'],
  // run() 把 unit 成功（null）原样透出，会让 `if (r !== null)` 把删除成功判成失败
  ['run 的 null 归一契约被破坏', 'ui/src/store.js', 'return result === null || result === undefined ? true : result', 'return result', 'run() 必须把成功时的 null/undefined 归一成 true'],
]

function runCheck() {
  const result = spawnSync(process.execPath, [copyCheck], { encoding: 'utf8' })
  return { code: result.status, output: result.stdout + result.stderr }
}

/** 注入一处改动、跑检查、还原；返回检查是否报出了期望的提示 */
function checkMutation(file, from, to, expected) {
  const path = join(copyRoot, file)
  const original = readFileSync(path, 'utf8')
  if (!original.includes(from)) {
    console.error(`!! 注入点已失效（${file} 里找不到 ${JSON.stringify(from)}），请更新本文件的 mutations`)
    return false
  }
  writeFileSync(path, original.replace(from, to))
  try {
    const result = runCheck()
    const caught = result.code !== 0 && result.output.includes(expected)
    if (!caught) console.error(result.output.trim())
    return caught
  } finally {
    writeFileSync(path, original)
  }
}

let failed = 0
try {
  cpSync(join(uiRoot, 'src'), join(copyUi, 'src'), { recursive: true })
  // package.json 里的 "type": "module" 必须带上：缺了它 node --check 会把 .js 当 CommonJS，
  // 对 ESM 语法错误的判定就和真实项目不一致
  cpSync(join(uiRoot, 'package.json'), join(copyUi, 'package.json'))
  mkdirSync(copyScripts, { recursive: true })
  cpSync(sourceCheck, copyCheck)
  mkdirSync(copyShell, { recursive: true })
  for (const name of readdirSync(join(projectRoot, 'src-tauri/src')).filter((name) => name.endsWith('.rs'))) {
    cpSync(join(projectRoot, 'src-tauri/src', name), join(copyShell, name))
  }
  symlinkSync(join(uiRoot, 'node_modules'), nodeModulesLink, 'junction')
  linked = true

  const baseline = runCheck()
  console.log(`${baseline.code === 0 ? 'ok' : '!!'} 基线（未注入）通过`)
  if (baseline.code !== 0) {
    console.error(baseline.output.trim())
    failed++
  }

  for (const [name, file, from, to, expected] of mutations) {
    const caught = checkMutation(file, from, to, expected)
    console.log(`${caught ? 'ok' : '!!'} ${name}`)
    if (!caught) failed++
  }

  // 命令没注册进 generate_handler!（main.rs 是 CRLF，按正则替换）
  const mainPath = join(copyShell, 'main.rs')
  const mainOriginal = readFileSync(mainPath, 'utf8')
  const mainMutated = mainOriginal.replace(/commands::account_rename,\r?\n/, '')
  writeFileSync(mainPath, mainMutated)
  let result = runCheck()
  writeFileSync(mainPath, mainOriginal)
  const registrationCaught = mainMutated !== mainOriginal && result.code !== 0 && result.output.includes('没有注册进 generate_handler!')
  console.log(`${registrationCaught ? 'ok' : '!!'} 命令没注册`)
  if (!registrationCaught) {
    console.error(result.output.trim())
    failed++
  }

  result = runCheck()
  console.log(`${result.code === 0 ? 'ok' : '!!'} 还原后基线通过`)
  if (result.code !== 0) {
    console.error(result.output.trim())
    failed++
  }
} finally {
  // 先单独摘掉目录联接，再删副本，避免顺着联接删到本仓库的 node_modules
  if (linked) rmdirSync(nodeModulesLink)
  rmSync(copyRoot, { recursive: true, force: true })
}

console.log(failed ? `\n${failed} 项未通过` : '\n全部变异都被抓住')
process.exit(failed ? 1 : 0)
