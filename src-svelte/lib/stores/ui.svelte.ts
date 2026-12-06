/**
 * 跨组件 UI 状态：日志抽屉开关、深/浅主题、当前工作台等（与业务数据无关的界面状态）。
 *
 * 文件名必须带 .svelte：Svelte 5 约定在组件外的 .ts 里使用 $state 等 rune 时，
 * 只有 .svelte.ts 会被编译器按响应式源码处理，普通 .ts 不行。
 *
 * 【顶层约束】本文件处于 app.svelte → text.ts → 本文件 这条导入链的末端，
 * 因此不要在这里 import appStore / imageaiStore：那会把链闭合成环，imageai 顶层的
 * onScopeReset 会在 app 初始化未完时访问尚未赋值的变量（TDZ）。
 */
import { emitTo } from '@tauri-apps/api/event';

/** 主题取值：dark=深色「教练席海军蓝」（默认），light=浅色「日间球场」。 */
export type Theme = 'dark' | 'light';
const THEME_KEY = 'ngm-theme'; // localStorage 记忆键名

/** 界面语言：zh-CN=简体中文（默认）/ zh-TW=繁體中文 / en=English。
 *  取值同时是 text.ts 三字典的分发键；不自动探测浏览器语言——
 *  用户显式选一次即持久化，探测会在中英用户间给出意外默认值。 */
export type Lang = 'zh-CN' | 'zh-TW' | 'en';
const LANG_KEY = 'ngm-lang';

/** 工作台：'archive'=存档资料 / 'replace'=批量·单人头像替换 / 'ai'=AI生成头像。
 *  顺序即主流程顺序（先备料 → 再替换 → 可选 AI 生图），顶栏序号圆按此顺序排列。 */
export type Workbench = 'archive' | 'replace' | 'ai';

/** 独立帮助窗口的标签；窗口内文档页签由 URL 与 help:tab 事件维护，不占主窗口状态。 */
const HELP_WINDOW = 'help';

/** 主窗口切主题/语言后，把新值推给已打开的帮助窗口；窗口没开时 emit 会失败，静默忽略。 */
function syncHelpWindow(event: 'help:theme' | 'help:lang', value: Theme | Lang) {
  if (!('__TAURI_INTERNALS__' in window)) return; // 浏览器调试无 Tauri 事件通道
  void emitTo(HELP_WINDOW, event, value).catch(() => {});
}

/** 启动时读取上次选择的主题（没有记录时默认深色）。 */
function readTheme(): Theme {
  try {
    return localStorage.getItem(THEME_KEY) === 'light' ? 'light' : 'dark';
  } catch {
    return 'dark'; // 隐私模式等无法访问 localStorage 时静默回退
  }
}

/** 启动时读取上次选择的语言（没有记录或值非法时默认简体中文）。 */
function readLang(): Lang {
  try {
    const v = localStorage.getItem(LANG_KEY);
    return v === 'zh-TW' || v === 'en' ? v : 'zh-CN';
  } catch {
    return 'zh-CN'; // 与 readTheme 同款：存储不可用时静默回退
  }
}

export const ui = $state({
  logOpen: false, // 日志抽屉是否打开
  theme: readTheme() as Theme, // 当前主题（写入 <html data-theme> 切换整套 CSS 令牌）
  lang: readLang() as Lang, // 当前界面语言（text.ts 按此键分发三语文案）
  /** 当前工作台。与 logOpen 同类——它是「界面在哪一屏」，不是业务数据，故放这里而非 appStore；
   *  也不持久化：每次启动都从「存档资料」开始，用户先看清手里有什么料。 */
  workbench: 'archive' as Workbench,
});

/** 把当前主题写到 <html data-theme>——这是深/浅两套 CSS 变量的唯一切换开关。 */
export function applyTheme() {
  document.documentElement.dataset.theme = ui.theme;
}

/** 深/浅切换，并把选择持久化到 localStorage（下次启动沿用）。 */
export function toggleTheme() {
  ui.theme = ui.theme === 'dark' ? 'light' : 'dark';
  try {
    localStorage.setItem(THEME_KEY, ui.theme);
  } catch {
    // 存储不可用时仅对本次会话生效
  }
  applyTheme();
  syncHelpWindow('help:theme', ui.theme);
}

/** 切换界面语言并持久化（侧栏「语言」菜单调用）。 */
export function setLang(lang: Lang) {
  ui.lang = lang;
  syncHelpWindow('help:lang', lang);
  try {
    localStorage.setItem(LANG_KEY, lang);
  } catch {
    // 存储不可用时仅对本次会话生效
  }
}
