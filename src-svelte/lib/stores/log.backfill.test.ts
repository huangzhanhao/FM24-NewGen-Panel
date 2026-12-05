/** 日志回填合并（docs/前端分册/01 §12.8）：历史 + 查询期间新到的增量，既不重复也不丢。
 *  改动 log.svelte.ts 的 linesAfterAnchor / trimDisplay，或 app.svelte.ts 的 reloadLogs 前先看这里。 */
import { beforeEach, describe, expect, it, vi } from 'vitest';

const { invoke, listen } = vi.hoisted(() => ({ invoke: vi.fn(), listen: vi.fn(async () => () => {}) }));
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('@tauri-apps/api/event', () => ({ listen }));

import { logLinesNotIn, logStore, linesAfterAnchor, newerThanHistory, trimDisplay } from './log.svelte';
import { reloadLogs } from './app.svelte';
import type { LogLine } from '../types';

const line = (message: string): LogLine => ({ ts: '2026-11-30 10:00:00', level: 'INFO', module: 'app', message });

beforeEach(() => {
  invoke.mockReset();
  logStore.lines = [];
  logStore.level = 'INFO';
  logStore.only = false;
});

describe('linesAfterAnchor', () => {
  it('取锚点之后的全部日志（用最后一条与锚点相同的行定位）', () => {
    const lines = [line('a'), line('b'), line('c')];
    expect(linesAfterAnchor(lines, line('b'))).toEqual([line('c')]);
  });

  it('锚点为空：视为全部都是增量', () => {
    const lines = [line('a'), line('b')];
    expect(linesAfterAnchor(lines, null)).toEqual(lines);
  });

  it('找不到锚点：返回 null 交由调用方退回差集（不能当作空增量，否则静默丢日志）', () => {
    expect(linesAfterAnchor([line('x')], line('z'))).toBeNull();
  });

  it('重复内容的行以最后一条为准：避免把同文旧行误当锚点而多留一段', () => {
    const lines = [line('dup'), line('m'), line('dup'), line('n')];
    expect(linesAfterAnchor(lines, line('dup'))).toEqual([line('n')]);
  });

  it('切换过滤级别（旧显示里没有新过滤集的行）时退回多重集差，窗口增量不丢', () => {
    const history = [line('e1')]; // 新过滤集（ERROR only）只有一条，且旧显示里没有它 → 锚点必然缺失
    const current = [line('i1'), line('i2')]; // 旧显示是 INFO，查询期间新到两条
    expect(linesAfterAnchor(current, history[0])).toBeNull();
    expect(newerThanHistory(current, history)).toEqual([line('i1'), line('i2')]);
  });
});

describe('logLinesNotIn', () => {
  it('同内容重复行按次数互相抵消，保留重复语义', () => {
    const current = [line('a'), line('a'), line('b')];
    const history = [line('a')];
    expect(logLinesNotIn(current, history)).toEqual([line('a'), line('b')]);
  });
});

describe('trimDisplay', () => {
  it('超过 10000 行时从头部裁掉多余行', () => {
    logStore.lines = Array.from({ length: 10_001 }, (_, i) => line(`l${i}`));
    trimDisplay();
    expect(logStore.lines).toHaveLength(10_000);
    expect(logStore.lines[0].message).toBe('l1'); // 丢掉最旧的一条
  });
});

describe('reloadLogs 合并', () => {
  it('查询期间新到的增量接在历史之后，且不与历史重复', async () => {
    const history = [line('h1'), line('h2')];
    // 模拟「查询进行中」：事件把 h3 追写到显示列表（历史上不含它）
    invoke.mockImplementationOnce(async () => {
      logStore.lines.push(line('h3'));
      return { items: history, total: 2 };
    });
    logStore.lines = [line('h1'), line('h2')]; // 显示里已有历史尾部，锚点找得到

    await reloadLogs();

    expect(logStore.lines.map((l) => l.message)).toEqual(['h1', 'h2', 'h3']);
  });

  it('历史已覆盖增量时不重复追加', async () => {
    const history = [line('h1'), line('h2'), line('h3')];
    invoke.mockImplementationOnce(async () => {
      // 窗口内事件收到的那条，其实已经包含在历史快照里
      logStore.lines.push(line('h3'));
      return { items: history, total: 3 };
    });
    logStore.lines = [line('h1'), line('h2')];

    await reloadLogs();

    expect(logStore.lines.map((l) => l.message)).toEqual(['h1', 'h2', 'h3']);
  });

  it('被更晚的一次回查取代时，本次结果整体作废、不动当前显示', async () => {
    let releaseFirst = () => {};
    const firstPage = new Promise((r) => (releaseFirst = () => r({ items: [line('old')], total: 1 })));
    invoke.mockImplementationOnce(() => firstPage);
    invoke.mockImplementationOnce(async () => ({ items: [line('new')], total: 1 }));

    const p1 = reloadLogs();
    const p2 = reloadLogs();
    await p2;
    expect(logStore.lines.map((l) => l.message)).toEqual(['new']);

    releaseFirst();
    await p1;
    expect(logStore.lines.map((l) => l.message)).toEqual(['new']); // 旧回查不覆盖
  });
});
