/** 状态层并发与刷新一致性（docs/前端分册/01 §12.3/12.4/12.12/12.13/12.17/12.22）。
 *  这些用例锁定「旧响应不得覆盖新状态」「轻量任务互斥」「切组补探活」「写盘后统一刷新」四条不变量；
 *  改动 app.svelte.ts 的 refreshSnapshot / runTask / refreshPackProbe / refreshAfterMappingWrite 前先看这里。 */
import { beforeEach, describe, expect, it, vi } from 'vitest';

const { invoke, listen, handlers } = vi.hoisted(() => ({
  invoke: vi.fn(),
  handlers: new Map<string, (e: { payload: unknown }) => void>(),
  listen: vi.fn(async (event: string, handler: (e: { payload: unknown }) => void) => {
    handlers.set(event, handler);
    return () => handlers.delete(event);
  }),
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('@tauri-apps/api/event', () => ({ listen }));

import {
  appStore,
  applySnapshot,
  initListeners,
  onScopeReset,
  refreshAfterMappingWrite,
  refreshPackProbe,
  refreshSnapshot,
  runTask,
} from './app.svelte';
import { logStore } from './log.svelte';
import type { AppSnapshot, IntegrityResult, LogLine } from '../types';

/** 最小可用快照：只有本组用例关心的字段有值。 */
const snapOf = (over: Partial<AppSnapshot> = {}): AppSnapshot => ({
  profiles: [],
  currentProfile: 'No Profile',
  groups: [],
  currentGroup: null,
  currentRtf: '',
  currentFm: '',
  replacing: false,
  configXml: null,
  packConfigXml: null,
  logPath: '',
  rosterCount: 0,
  rosterKind: null,
  ...over,
});

/** 可手动兑现的 promise：模拟「先发后到」的 IPC 响应顺序。 */
function deferred<T>() {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((r) => (resolve = r));
  return { promise, resolve };
}

const logLine = (message: string): LogLine => ({ ts: '2026-01-01T00:00:00Z', level: 'INFO', module: 'm', message });

const blank = { status: '', value: 0, current: 0, total: 0 };

beforeEach(() => {
  invoke.mockReset();
  handlers.clear();
  logStore.lines = [];
  appStore.snapshot = null;
  appStore.profilePreview = null;
  appStore.selectedProfile = 'No Profile';
  appStore.taskRunning = false;
  appStore.task = { ...blank };
  appStore.progress = { ...blank };
  appStore.snapshotVersion = 0;
  appStore.snapshotReadPath = null;
  appStore.packProbe = null;
  appStore.packProbeGroup = '';
  appStore.packProbing = false;
});

describe('refreshSnapshot 代次守卫（§12.22）', () => {
  it('先发后到的旧快照不覆盖已落地的新快照', async () => {
    const first = deferred<AppSnapshot>();
    const second = deferred<AppSnapshot>();
    invoke
      .mockImplementationOnce(() => first.promise)
      .mockImplementationOnce(() => second.promise);

    const p1 = refreshSnapshot();
    const p2 = refreshSnapshot();

    second.resolve(snapOf({ currentProfile: 'B' }));
    await p2;
    expect(appStore.snapshot?.currentProfile).toBe('B');

    // 旧请求迟到：必须被丢弃，否则档位/组/replacing 全部回退
    first.resolve(snapOf({ currentProfile: 'A' }));
    await p1;
    expect(appStore.snapshot?.currentProfile).toBe('B');
  });

  it('命令返回的权威快照会作废在途刷新：迟到的 get_app_state 不回写', async () => {
    const inFlight = deferred<AppSnapshot>();
    invoke.mockImplementationOnce(() => inFlight.promise);
    appStore.snapshot = snapOf({ currentProfile: 'A' });

    const pending = refreshSnapshot();
    // 期间一次命令落地（切档成功）
    await applySnapshot(snapOf({ currentProfile: 'B', currentGroup: 'g2' }));
    expect(appStore.snapshot.currentProfile).toBe('B');

    inFlight.resolve(snapOf({ currentProfile: 'A', currentGroup: 'g1' }));
    await pending;
    expect(appStore.snapshot.currentProfile).toBe('B');
    expect(appStore.snapshot.currentGroup).toBe('g2');
  });
});

describe('runTask 互斥（§12.3）', () => {
  it('已有轻量任务在跑时，第二次触发直接拒绝且不覆盖当前任务名', async () => {
    let release = () => {};
    const pending = new Promise<void>((r) => (release = r));
    const first = runTask('扫描RTF', () => pending);
    expect(appStore.task.status).toBe('扫描RTF');

    await expect(runTask('扫描头像', async () => {})).rejects.toThrow();
    expect(appStore.task.status).toBe('扫描RTF'); // 未被执行中的第二次覆盖
    expect(appStore.taskRunning).toBe(true);

    release();
    await first;
    expect(appStore.taskRunning).toBe(false);
  });

  it('前一个任务结束后可以正常启动下一个', async () => {
    await runTask('检查完整性', async () => {});
    await expect(runTask('扫描RTF', async () => {})).resolves.toBeUndefined();
  });
});

describe('refreshPackProbe 切组补探（§12.4）', () => {
  it('探活期间切了组：旧结论丢弃，并自动为新组补发一次探活', async () => {
    const pending: Array<(v: IntegrityResult) => void> = [];
    const called: string[] = [];
    invoke.mockImplementation((cmd: string, args: { imgDir: string }) => {
      if (cmd !== 'probe_pack') return Promise.resolve(null);
      called.push(args.imgDir);
      return new Promise<IntegrityResult>((r) => pending.push(r));
    });

    appStore.snapshot = snapOf({ currentGroup: 'g1' });
    const probing = refreshPackProbe(); // 对 g1 探活，挂起
    expect(called).toEqual(['g1']);

    // 等 g1 的探活进入在途态后再切组（否则 applySnapshot 会自己发起一次）
    await Promise.resolve();
    await applySnapshot(snapOf({ currentGroup: 'g2' }));
    // 在途期间不重复发起
    expect(called).toEqual(['g1']);

    pending[0]({ status: 'complete', missing: [], extra: [], found: 1, expectedTotal: 1, standard: 3 } as IntegrityResult);
    await probing;
    await Promise.resolve();

    // 旧组结论被丢弃，且确实为新组补探了一次
    expect(called).toEqual(['g1', 'g2']);
    expect(appStore.packProbeGroup).toBe(''); // g2 的结论还没回来
  });
});

describe('作用域变更通知（§12.17）', () => {
  it('切档/切组时触发注册钩子；同作用域刷新不触发', async () => {
    const hook = vi.fn();
    const off = onScopeReset(hook);
    try {
      await applySnapshot(snapOf({ currentProfile: 'A', currentGroup: 'g1' }));
      expect(hook).not.toHaveBeenCalled(); // 首次赋值不算作用域变更

      await applySnapshot(snapOf({ currentProfile: 'A', currentGroup: 'g1' })); // 原地刷新
      expect(hook).not.toHaveBeenCalled();

      await applySnapshot(snapOf({ currentProfile: 'A', currentGroup: 'g2' }));
      expect(hook).toHaveBeenCalledTimes(1);

      await applySnapshot(snapOf({ currentProfile: 'B', currentGroup: 'g2' }));
      expect(hook).toHaveBeenCalledTimes(2);

      off();
      await applySnapshot(snapOf({ currentProfile: 'C', currentGroup: 'g2' }));
      expect(hook).toHaveBeenCalledTimes(2); // 注销后不再回调
    } finally {
      off();
    }
  });
});

describe('refreshAfterMappingWrite 写后统一刷新（§12.12/§12.13）', () => {
  it('快照有 config.xml 路径：刷新快照、记已读路径并抬版本', async () => {
    const xml = 'D:/save/config.xml';
    invoke.mockImplementationOnce(async () =>
      snapOf({ currentProfile: 'A', currentGroup: 'g1', configXml: { path: xml, exists: true } }),
    );
    const before = appStore.snapshotVersion;

    await refreshAfterMappingWrite();

    expect(appStore.snapshotReadPath).toBe(xml);
    expect(appStore.snapshotVersion).toBe(before + 1); // 快照预览与名单头像据此重取
  });

  it('没有 config.xml 路径也要抬版本，避免头像停在旧映射', async () => {
    invoke.mockImplementationOnce(async () => snapOf({ currentProfile: 'A', currentGroup: 'g1' }));
    const before = appStore.snapshotVersion;

    await refreshAfterMappingWrite();

    expect(appStore.snapshotVersion).toBe(before + 1);
    expect(appStore.snapshotReadPath).toBeNull();
  });
});

describe('initListeners 先订阅再回填（§12.2）', () => {
  it('订阅窗口内的替换进度与日志增量都不丢', async () => {
    const snap = deferred<AppSnapshot>();
    const logs = deferred<{ items: LogLine[] }>();
    invoke.mockImplementation((cmd: string) => {
      if (cmd === 'get_app_state') return snap.promise;
      if (cmd === 'query_logs') return logs.promise;
      return Promise.resolve(null);
    });

    const init = initListeners(async () => {});
    await vi.waitFor(() => expect(handlers.has('log:batch')).toBe(true));

    // 首快照返回前事件已到：进度直接入账（旧顺序「先查询后订阅」下这一条会丢）
    handlers.get('replace:progress')!({ payload: { status: '替换头像', value: 40, current: 2, total: 5 } });
    expect(appStore.progress.value).toBe(40);

    // 回填查询窗口内到达的 log:batch：锚点合并后不重不丢
    handlers.get('log:batch')!({ payload: [logLine('inc')] });
    logs.resolve({ items: [logLine('h1'), logLine('h2')] });
    snap.resolve(snapOf({ currentProfile: 'A' }));
    await init;

    expect(logStore.lines.map((l) => l.message)).toEqual(['h1', 'h2', 'inc']);
  });
});
