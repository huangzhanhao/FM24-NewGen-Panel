/** createPagedResource 骨架断言：全量落地/本地切片/筛选排序/令牌防乱序/门控/换代复位/错误态/外部共享源。
 *  manual 构造跳过 effect 接线（node 测试环境无 effect 根），直接驱动 reset() 测纯逻辑；
 *  换代的 effect 接线本身很薄（几行），随应用运行验证。改骨架前先看这里。
 *
 *  两种数据源各测一条通道：
 *  - fetch：骨架自己取全量（快照预览）。令牌/失败兜底/门控都在通道里。
 *  - source：全量由外部共享源持有（名单，见 stores/roster.svelte.ts）。骨架只读不复制，
 *    取数/换代/错误都在外部——这里的用例只断言「不重复取数、不清外部数据、loading 跟随外部」。
 *    响应性（外部换新引用 → view 重算）与真 store 联动，见 stores/roster.store.test.ts。 */
import { describe, expect, it, vi } from 'vitest';
import { PagedResource, type PagedResourceOptions, type PagedSource } from './pagedResource.svelte';

interface Row {
  uid: string;
}

/** 受控 fetch：手动 resolve，模拟「先发的请求后到」。 */
function deferred() {
  let resolve!: (v: Row[]) => void;
  const promise = new Promise<Row[]>((r) => (resolve = r));
  return { promise, resolve };
}

const rowsOf = (...uids: string[]): Row[] => uids.map((uid) => ({ uid }));

/** manual 构造（无 effect 接线）；fetch 默认空全量。 */
function setup(
  over: Partial<PagedResourceOptions<Row>> = {},
  fetch: NonNullable<PagedResourceOptions<Row>['fetch']> = vi.fn(async () => rowsOf()),
): { res: PagedResource<Row>; fetch: PagedResourceOptions<Row>['fetch'] } {
  const res = new PagedResource<Row>(
    { fetch, resetKey: () => 0, ...over },
    { manual: true },
  );
  return { res, fetch };
}

/** 外部共享源（非响应式版）：模拟「外部已有一份全量」。响应性见 roster.store.test.ts。 */
function externalSource(rows: Row[] | null, loading = false): PagedSource<Row> {
  return {
    rows: () => rows,
    revision: () => 0,
    loading: () => loading,
  };
}

describe('createPagedResource（本地分页骨架）', () => {
  it('全量落地：view 按 pageSize 切片，total 为全量条数，翻页是纯内存切片', async () => {
    const fetch = vi.fn(async () => rowsOf(...Array.from({ length: 20 }, (_, i) => `u${i + 1}`)));
    const { res } = setup({}, fetch);
    res.pageSize = 8; // 行数由面板实测写入（组件内）；测试里手动定档
    await res.reset();
    expect(fetch).toHaveBeenCalledTimes(1);
    expect(res.view.total).toBe(20);
    expect(res.view.items.map((r) => r.uid)).toEqual(['u1', 'u2', 'u3', 'u4', 'u5', 'u6', 'u7', 'u8']);
    expect(res.totalPages).toBe(3); // 20/8 向上取整

    res.page = 2; // 第 3 页只剩 4 条
    expect(res.view.items.map((r) => r.uid)).toEqual(['u17', 'u18', 'u19', 'u20']);
  });

  it('select 筛选/排序只影响 view，不重新取数', async () => {
    const fetch = vi.fn(async () => rowsOf('b1', 'a2', 'b2', 'a1'));
    const { res } = setup(
      {
        select: (rows) =>
          rows
            .filter((r) => r.uid.startsWith(res.search))
            .sort((a, b) => a.uid.localeCompare(b.uid)),
      },
      fetch,
    );
    res.pageSize = 4;
    await res.reset();
    expect(res.view.total).toBe(4);
    expect(res.view.items.map((r) => r.uid)).toEqual(['a1', 'a2', 'b1', 'b2']);

    res.search = 'a'; // 筛选：fetch 不再被调用，view 即时重算
    expect(fetch).toHaveBeenCalledTimes(1);
    expect(res.view.total).toBe(2);
    expect(res.view.items.map((r) => r.uid)).toEqual(['a1', 'a2']);
  });

  it('乱序防护：换代后迟到的前一份全量不得覆盖新结果', async () => {
    const d1 = deferred();
    const fetch = vi.fn().mockReturnValueOnce(d1.promise).mockResolvedValueOnce(rowsOf('B'));
    const { res } = setup({}, fetch);

    void res.reset(); // 换代#1 在途（d1）
    await res.reset(); // 换代#2 完成 → 采纳 B
    expect(res.result).toEqual(rowsOf('B'));

    d1.resolve(rowsOf('A')); // 换代#1 迟到
    await Promise.resolve();
    await Promise.resolve();
    expect(res.result).toEqual(rowsOf('B')); // 仍是被采纳的 B，不被迟到的 A 盖掉
  });

  it('shouldLoad=false：不发起取数（快照侧引导空态的门控）', async () => {
    const fetch = vi.fn();
    const { res } = setup({ shouldLoad: () => false }, fetch);
    await res.reset();
    expect(fetch).not.toHaveBeenCalled();
    expect(res.result).toBeNull();
  });

  it('换代复位：回第 1 页、清搜索、清全量并调用 onReset', async () => {
    const onReset = vi.fn();
    const { res, fetch } = setup({ onReset }, vi.fn(async () => rowsOf('x')));
    await res.reset();
    res.page = 2;
    res.search = 'abc';

    await res.reset();
    expect(res.page).toBe(0);
    expect(res.search).toBe('');
    expect(onReset).toHaveBeenCalledTimes(2); // 首次装载 + 本次换代各一次
    expect(fetch).toHaveBeenCalledTimes(2);
    expect(res.view.total).toBe(1);
  });

  it('搜索草稿防抖：停顿 250ms 才生效，回车/清空立即生效，换代清空草稿', async () => {
    vi.useFakeTimers();
    try {
      const { res } = setup();
      await res.reset();
      res.pageSize = 4;
      res.page = 2;

      // 普通输入：只改草稿，生效词与页码都不动
      res.searchDraft = 'ab';
      res.commitSearch();
      expect(res.search).toBe('');
      expect(res.page).toBe(2);
      vi.advanceTimersByTime(249);
      expect(res.search).toBe('');
      vi.advanceTimersByTime(1); // 满 250ms 才提交，并回第 1 页
      expect(res.search).toBe('ab');
      expect(res.page).toBe(0);

      // 回车/失焦（immediate）：不等防抖
      res.page = 2;
      res.searchDraft = 'abc';
      res.commitSearch(true);
      expect(res.search).toBe('abc');
      expect(res.page).toBe(0);

      // 词没变（只补了空格）：不重算，也不把页码拨回第 1 页
      res.page = 1;
      res.searchDraft = ' abc ';
      res.commitSearch(true);
      expect(res.page).toBe(1);
      expect(res.search).toBe('abc');

      // 清空：立即生效，不等防抖
      res.searchDraft = '   ';
      res.commitSearch();
      expect(res.search).toBe('');

      // 换代：清掉草稿，挂起的防抖不得把旧词写回来
      res.searchDraft = 'zz';
      res.commitSearch();
      await res.reset();
      expect(res.searchDraft).toBe('');
      expect(res.search).toBe('');
      vi.advanceTimersByTime(1000);
      expect(res.search).toBe('');
    } finally {
      vi.useRealTimers();
    }
  });

  it('取数失败：onError 返回空全量（组件自行提示）', async () => {
    const { res } = setup(
      { onError: () => rowsOf() },
      vi.fn(async () => {
        throw new Error('boom');
      }),
    );
    await res.reset();
    expect(res.result).toEqual([]);
    expect(res.view.total).toBe(0);
  });

  it('页码越界：view 夹取显示页，page 字段本身由 effect 回写', async () => {
    // 分工说明：view 里的 Math.min(page, last) 是**显示层**夹取（本用例覆盖）；
    // 把 page 字段真正改回 last 的逻辑在构造函数的 $effect 里——node 测试环境没有组件上下文，
    // $effect 回调不会执行（实测），故那半条留在实机走查（见 09 D-43）。
    const { res } = setup(
      {},
      vi.fn(async () => rowsOf(...Array.from({ length: 20 }, (_, i) => `u${i + 1}`))),
    );
    res.pageSize = 8;
    await res.reset();
    expect(res.totalPages).toBe(3);

    res.page = 2; // 第 3 页只剩 4 条
    expect(res.view.items.map((r) => r.uid)).toEqual(['u17', 'u18', 'u19', 'u20']);

    res.pageSize = 100; // 窗口放大：20 条只剩 1 页，page=2 已越界
    expect(res.totalPages).toBe(1);
    expect(res.view.items).toHaveLength(20); // 显示层夹到第 0 页，不是空页
    expect(res.page).toBe(2); // 字段仍是旧值：回写由 effect 负责，不在纯逻辑层
  });

  it('没有数据源：构造期就报错（不是运行期静默空态）', () => {
    expect(() => new PagedResource<Row>({ resetKey: () => 0 }, { manual: true })).toThrow(
      /fetch 或 source/,
    );
  });

  it('外部源模式：不自己取数，换代复位也不清外部全量', async () => {
    const fetch = vi.fn(async () => rowsOf('never'));
    const rows = rowsOf('e1', 'e2', 'e3');
    const res = new PagedResource<Row>(
      { source: externalSource(rows), fetch, resetKey: () => 0 },
      { manual: true },
    );
    res.pageSize = 2;
    await res.reset();

    expect(fetch).not.toHaveBeenCalled(); // 全量由外部持有，骨架不重复取
    expect(res.result).toBe(rows); // 同一引用：没有复制出第二份
    expect(res.view.total).toBe(3);
    expect(res.view.items.map((r) => r.uid)).toEqual(['e1', 'e2']);

    res.page = 1;
    res.search = 'e';
    await res.reset(); // 换代：视图复位，外部数据不受影响
    expect(res.page).toBe(0);
    expect(res.search).toBe('');
    expect(res.result).toBe(rows); // 仍是外部那一份
    expect(fetch).not.toHaveBeenCalled();
  });

  it('外部源模式：loading 跟随外部（骨架自己不置真）', () => {
    const idle = new PagedResource<Row>(
      { source: externalSource(rowsOf('a'), false), resetKey: () => 0 },
      { manual: true },
    );
    expect(idle.loading).toBe(false);

    const busy = new PagedResource<Row>(
      { source: externalSource(rowsOf('a'), true), resetKey: () => 0 },
      { manual: true },
    );
    expect(busy.loading).toBe(true); // 外部逐批交付期间：骨架据此把排序等重活推迟
  });

  it('外部源模式：select 在外部全量上生效（只读，不回写）', async () => {
    const rows = rowsOf('b1', 'a2', 'b2');
    const res = new PagedResource<Row>(
      {
        source: externalSource(rows),
        resetKey: () => 0,
        select: (items) => items.filter((r) => r.uid.startsWith('b')),
      },
      { manual: true },
    );
    res.pageSize = 4;
    await res.reset();
    expect(res.view.total).toBe(2);
    expect(res.view.items.map((r) => r.uid)).toEqual(['b1', 'b2']);
    expect(rows).toHaveLength(3); // 外部数组未被改写
  });
});
