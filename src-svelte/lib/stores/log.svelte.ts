/**
 * 日志的前端显示状态与过滤工具。
 * 后端日志器另有一份环形缓冲（供 query_logs 回查）；这里维护的是「用于显示」的列表 + 过滤条件。
 */
import type { LogLine } from '../types';

const MAX = 10_000; // 前端显示上限（超出则从头部丢弃，与后端环形缓冲一致）
// 级别口径对齐 Rust log 门面（Trace/Debug/Info/Warn/Error，显示串沿用 v1 拼写 WARNING）。
// as const 把数组锁定为字面量类型（而不是宽泛的 string[]），便于类型推导。
export const LEVELS = ['TRACE', 'DEBUG', 'INFO', 'WARNING', 'ERROR'] as const;

/** 日志环形缓冲 + 过滤条件（对等旧版 LogTab 的 log_store + _filter_log）。
 * $state 让这个对象响应式：lines/level/only 变化时，日志面板会自动刷新。 */
export const logStore = $state({
  lines: [] as LogLine[],   // 当前显示的日志行
  level: 'INFO' as string,  // 过滤级别阈值
  only: false,              // true=仅该级别；false=该级别及以上
});

/** 追写一批日志（收到后端 log:batch 事件时调），并保证不超 MAX。 */
export function appendLogBatch(batch: LogLine[]) {
  logStore.lines.push(...batch);
  if (logStore.lines.length > MAX) {
    // 从头部删掉多出的条数，保留最新 MAX 条（与后端环形缓冲同语义）。
    logStore.lines.splice(0, logStore.lines.length - MAX);
  }
}

/** 按 MAX 裁掉头部多余行（整表回填后调）。 */
export function trimDisplay() {
  if (logStore.lines.length > MAX) logStore.lines.splice(0, logStore.lines.length - MAX);
}

/** 两行是否同一条日志（无 id，只能按全内容比对）。内容完全相同的两条相邻日志会被视为同一条，
 *  这是已知取舍：日志行本身不含唯一标识，除非后端补 id。 */
function sameLine(a: LogLine, b: LogLine): boolean {
  return a.ts === b.ts && a.level === b.level && a.module === b.module && a.message === b.message;
}

/** 取「锚点之后」的日志：在 lines 里找最后一条与锚点相同的行，返回它之后的全部内容。
 *  用于「历史回填 + 查询期间新到的增量」合并——锚点即历史快照的最后一行，
 *  它之后的内容必然是查询开始后才产生的，既不重复也不丢。
 *  返回 null 表示**锚点不在当前显示里**（典型：切换过滤级别后，旧显示里没有新过滤集的行），
 *  此时调用方应退回多重集差（logLinesNotIn），不能当作空增量，否则会静默丢日志。 */
export function linesAfterAnchor(lines: LogLine[], anchor: LogLine | null): LogLine[] | null {
  if (!anchor) return lines.slice();
  for (let i = lines.length - 1; i >= 0; i--) {
    if (sameLine(lines[i], anchor)) return lines.slice(i + 1);
  }
  return null;
}

/** 多重集差：返回 current 中「在 history 里找不到同内容配对」的行。
 *  用于锚点缺失时的退路——同内容重复行按出现次数互相抵消，保留重复语义。 */
export function logLinesNotIn(current: LogLine[], history: LogLine[]): LogLine[] {
  const key = (l: LogLine) => `${l.ts}\u0000${l.level}\u0000${l.module}\u0000${l.message}`;
  const counts = new Map<string, number>();
  for (const l of history) {
    const k = key(l);
    counts.set(k, (counts.get(k) ?? 0) + 1);
  }
  const out: LogLine[] = [];
  for (const l of current) {
    const k = key(l);
    const n = counts.get(k) ?? 0;
    if (n > 0) counts.set(k, n - 1);
    else out.push(l);
  }
  return out;
}

/** 回填时应追加的增量：优先用锚点切尾（精确）；锚点缺失（切过滤级别）时退回多重集差（不丢）。 */
export function newerThanHistory(current: LogLine[], history: LogLine[]): LogLine[] {
  const tail = linesAfterAnchor(current, history.length ? history[history.length - 1] : null);
  return tail ?? logLinesNotIn(current, history);
}

/** 清空显示（切换过滤条件重新回填前调）。 */
export function clearDisplay() {
  logStore.lines = [];
}

/** 按级别阈值或「仅该级别」过滤（与后端 logger.query 的过滤逻辑一致）。
 * 思路：把级别转为在 LEVELS 里的序号，序号越大级别越高；按 only 决定“等于”还是“大于等于”。 */
export function filterLines(lines: LogLine[], level: string, only: boolean): LogLine[] {
  const want = LEVELS.indexOf(level as (typeof LEVELS)[number]);
  return lines.filter((l) => {
    const cur = LEVELS.indexOf(l.level as (typeof LEVELS)[number]);
    return only ? cur === want : cur >= want;
  });
}
