/** 名单共享源（stores/roster.svelte.ts）断言：一条流、一个数组、两个消费方同源。
 *
 *  这里的用例钉住的是「单人卡不再持有第二份全量」的几条硬约束：
 *  - 同代幂等：两处同时订阅（useRoster 在两个组件里各调一次）也只发一条流；
 *  - 渐进与落地分离：#rows 逐批增长供表格随到随显，#settled 只在整份落地后才给单人卡搜索用；
 *  - 换代作废：旧流迟到批次不得写回（否则切档后名单会串档）；
 *  - 错误一次性：两个消费方不会各弹一次窗；
 *  - 引用回收：无人使用即释放全量，不在后台留着十几万行。
 *  - 与骨架联动：分页骨架的 source 模式读的就是这同一份数组（引用相等），批次到达即重算 view。
 *
 *  改动 roster.svelte.ts 或 pagedResource 的 source 分支前先看这里。 */
import { beforeEach, describe, expect, it, vi } from 'vitest';

const { invoke, listen, stream } = vi.hoisted(() => ({
  invoke: vi.fn(),
  listen: vi.fn(),
  stream: vi.fn(),
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('@tauri-apps/api/event', () => ({ listen }));
// 只换掉取数通道，api 其余方法保持原样（app.svelte.ts 等模块也 import 了它）
vi.mock('../services/api', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../services/api')>();
  return { ...actual, api: { ...actual.api, queryPlayersStream: stream } };
});

import { rosterStore } from './roster.svelte';
import { PagedResource } from '../ui/pagedResource.svelte';
import type { PlayerRecord } from '../types';

const rec = (uid: string, over: Partial<PlayerRecord> = {}): PlayerRecord => ({
  uid,
  primaryNat: 'England',
  secNat: '',
  name: `名 ${uid}`,
  hairLength: '',
  hairColor: '',
  ethnicityCode: '',
  kind: 'playerMale',
  ...over,
});

const rowsOf = (...uids: string[]): PlayerRecord[] => uids.map((u) => rec(u));

/** 一排微任务 + 一个宏任务：让 fire-and-forget 的 #load 走完（含 stream mock 的 resolve 与收尾）。 */
const flush = () => new Promise((r) => setTimeout(r, 0));

/** 模块级单例：每个用例前强制回到「无人持有 + 无数据」的初始态。 */
function resetStore(): void {
  vi.useFakeTimers();
  rosterStore.retain()(); // 持有即取到释放函数，立刻释放 → 排一次延迟回收
  vi.advanceTimersByTime(0); // 让延迟回收真的执行（#drop）
  vi.useRealTimers();
  rosterStore.takeError(); // 清掉上一个用例可能留下的错误体
}

beforeEach(() => {
  stream.mockReset();
  resetStore();
});

describe('rosterStore（名单共享源）', () => {
  it('同代幂等：两处订阅也只发一条流，落地后渐进名单与完整名单是同一引用', async () => {
    stream.mockImplementation(async (onBatch: (b: PlayerRecord[] | null) => void) => {
      onBatch(rowsOf('u1', 'u2'));
    });

    rosterStore.ensure(1);
    rosterStore.ensure(1); // 第二个消费方（另一个组件）同时订阅
    await flush();

    expect(stream).toHaveBeenCalledTimes(1); // 一条流：不再由两个组件各拉一遍
    expect(rosterStore.rows?.map((r) => r.uid)).toEqual(['u1', 'u2']);
    expect(rosterStore.settledRows).toBe(rosterStore.rows); // 落地后同引用，不额外占内存
    expect(rosterStore.loading).toBe(false);
  });

  it('渐进交付：批次到达即换新引用，完整名单在整份落地前保持为空', async () => {
    let emit!: (b: PlayerRecord[] | null) => void;
    let done!: () => void;
    const gate = new Promise<void>((r) => (done = r));
    stream.mockImplementation(async (onBatch: (b: PlayerRecord[] | null) => void) => {
      emit = onBatch;
      await gate;
    });

    rosterStore.ensure(1);
    expect(rosterStore.loading).toBe(true);

    emit(rowsOf('a1'));
    const first = rosterStore.rows;
    expect(first?.map((r) => r.uid)).toEqual(['a1']);
    expect(rosterStore.settledRows).toBeNull(); // 半份名单不能当完整名单交给单人卡搜索

    emit(rowsOf('a2'));
    expect(rosterStore.rows?.map((r) => r.uid)).toEqual(['a1', 'a2']);
    expect(rosterStore.rows).not.toBe(first); // 换新数组：引用变化才是下游重算信号

    done();
    await flush();
    expect(rosterStore.settledRows?.map((r) => r.uid)).toEqual(['a1', 'a2']);
    expect(rosterStore.loading).toBe(false);
  });

  it('内容特征按批累计：球员/职员同场、拓展字段与性别（四类都命中后不再扫）', async () => {
    const detailed = {
      skinCode: '1', avatar: '', isNewgen: '是', club: '', age: '', height: '',
      based: '', preferredJob: '', ca: '', pa: '', rca: '', gender: '男', extraFields: [],
    };
    stream.mockImplementation(async (onBatch: (b: PlayerRecord[] | null) => void) => {
      onBatch([rec('p1')]); // 球员、无拓展字段
      onBatch([rec('s1', { kind: 'staffMale', detailed })]); // 职员 + detailed + gender
    });

    rosterStore.ensure(1);
    await flush();

    expect(rosterStore.hasPlayer).toBe(true);
    expect(rosterStore.hasStaff).toBe(true);
    expect(rosterStore.hasDetailed).toBe(true);
    expect(rosterStore.hasGender).toBe(true);
  });

  it('换代作废：旧流迟到的批次不得写回新代名单', async () => {
    let emitOld!: (b: PlayerRecord[] | null) => void;
    let doneOld!: () => void;
    const oldGate = new Promise<void>((r) => (doneOld = r));
    stream
      .mockImplementationOnce(async (onBatch: (b: PlayerRecord[] | null) => void) => {
        emitOld = onBatch;
        onBatch(rowsOf('S1')); // 旧代已交付一块
        await oldGate;
      })
      .mockImplementationOnce(async (onBatch: (b: PlayerRecord[] | null) => void) => {
        onBatch(rowsOf('N1', 'N2')); // 新代
      });

    rosterStore.ensure(1);
    await flush();
    expect(rosterStore.rows?.map((r) => r.uid)).toEqual(['S1']);

    rosterStore.ensure(2); // 换代（切档/替换收尾）
    await flush();
    expect(rosterStore.rows?.map((r) => r.uid)).toEqual(['N1', 'N2']);

    emitOld(rowsOf('S2')); // 旧代迟到批次
    expect(rosterStore.rows?.map((r) => r.uid)).toEqual(['N1', 'N2']);

    doneOld();
    await flush();
    expect(rosterStore.rows?.map((r) => r.uid)).toEqual(['N1', 'N2']); // 旧流的收尾同样不得覆盖
  });

  it('取数失败：错误只给第一个取走者，状态被清空且同代允许重取', async () => {
    stream.mockImplementationOnce(async () => {
      throw new Error('boom');
    });
    rosterStore.ensure(1);
    await flush();

    expect(rosterStore.rows).toBeNull();
    expect(rosterStore.settledRows).toBeNull();
    expect(rosterStore.loading).toBe(false);

    const e = rosterStore.takeError();
    expect((e as Error).message).toBe('boom');
    expect(rosterStore.takeError()).toBeUndefined(); // 第二个消费方取不到 → 不会重复弹窗

    stream.mockImplementationOnce(async (onBatch: (b: PlayerRecord[] | null) => void) => {
      onBatch(rowsOf('r1'));
    });
    rosterStore.ensure(1); // 同代重取：失败后 #generation 已复位
    await flush();
    expect(rosterStore.rows?.map((r) => r.uid)).toEqual(['r1']);
  });

  it('引用回收：最后一个使用者释放后延迟一拍清空，再取用按当前代次重取', async () => {
    stream.mockImplementation(async (onBatch: (b: PlayerRecord[] | null) => void) => {
      onBatch(rowsOf('a1'));
    });

    rosterStore.ensure(1);
    await flush();
    expect(rosterStore.rows?.map((r) => r.uid)).toEqual(['a1']);

    const release = rosterStore.retain();
    release();
    expect(rosterStore.rows).not.toBeNull(); // 延迟一拍：同一次切换里新组件可能紧跟着挂载
    await flush();
    expect(rosterStore.rows).toBeNull();
    expect(rosterStore.settledRows).toBeNull();
    expect(rosterStore.hasPlayer).toBe(false);

    rosterStore.ensure(1);
    await flush();
    expect(stream).toHaveBeenCalledTimes(2); // 回收后确实重新取了一次
  });

  it('与分页骨架联动：骨架读的是同一份数组，批次到达即重算 view', async () => {
    let emit!: (b: PlayerRecord[] | null) => void;
    const pending = new Promise<void>(() => {}); // 流停在交付期间（不落地）
    stream.mockImplementation(async (onBatch: (b: PlayerRecord[] | null) => void) => {
      emit = onBatch;
      await pending;
    });

    // 骨架先挂载（与 PlayersTable 同款：source 模式 + 代次复位键）
    const paged = new PagedResource<PlayerRecord>(
      { source: rosterStore.source, resetKey: () => 1 },
      { manual: true },
    );
    paged.pageSize = 2; // 落地 4 行 = 两页，翻页才有意义
    expect(paged.view.total).toBe(0);

    rosterStore.ensure(1);
    emit(rowsOf('a1', 'a2'));
    expect(paged.result).toBe(rosterStore.rows); // 同一引用：没有第二份十几万行
    expect(paged.view.total).toBe(2);
    expect(paged.loading).toBe(true); // loading 跟随共享源

    emit(rowsOf('a3', 'a4'));
    expect(paged.view.total).toBe(4); // 每个批次都让表格派生重算

    paged.page = 1;
    expect(paged.view.items.map((r) => r.uid)).toEqual(['a3', 'a4']);
  });
});
