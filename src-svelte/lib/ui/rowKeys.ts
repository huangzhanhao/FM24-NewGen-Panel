/**
 * 行身份键：给「可能重复的业务 ID」造一把按行唯一的键。
 *
 * 【为什么要单独一把键】快照表（config.xml）里同一个 to(UID) 可以有多条 from(图片)，
 * 即同一球员出现多行。UID 是**球员身份**，适合承载业务（勾选/入队）；但它不足以区分**行**，
 * 用它当资源键（图片路径、缩略图、气泡缓存）时后解析的一条会覆盖前一条，两行显示同一张图。
 *
 * 【键的形状】首现 = 原 ID，其后 = `ID#2`、`ID#3`…
 * 无重复（绝大多数情况）时与 ID 完全相同，因此既有行为与既有勾选键都不受影响。
 *
 * 【为什么用 WeakMap】分页/筛选都是对同一批对象做 slice/filter，元素引用不变，
 * 所以按对象查键在翻页、筛选、排序之后依然命中；WeakMap 不阻止条目被回收。
 * 换一代数据（重新读取快照）会得到新的对象，旧键随之自然消失，不需要显式清理。
 */
export function buildRowKeys<T extends object>(
  rows: T[] | null,
  idOf: (row: T) => string,
): WeakMap<T, string> {
  const keys = new WeakMap<T, string>();
  if (!rows) return keys;
  const seen = new Map<string, number>();
  for (const row of rows) {
    const id = idOf(row);
    const n = (seen.get(id) ?? 0) + 1;
    seen.set(id, n);
    keys.set(row, n === 1 ? id : `${id}#${n}`);
  }
  return keys;
}
