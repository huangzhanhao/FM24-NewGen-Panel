/** 队列订阅失败可重试与部分订阅回滚（01 §12.1 / 04 §7，与 app.init.test.ts 同口径）。
 *  旧实现任一 listen 失败会留下「半个订阅」：队列进度收得到、收尾收不到，queueRunning 卡在 true。
 *  改动 imageai.svelte.ts 的 initQueueListeners 前先看这里。 */
import { describe, expect, it, vi } from 'vitest';

// 可控的 listen：指定事件抛错，其余记录 unlisten 供断言回滚。
const { listen, state } = vi.hoisted(() => {
  const state = { failEvent: 'gen:queue:finished' as string | null, unlistens: [] as string[] };
  const listen = vi.fn(async (event: string) => {
    if (state.failEvent === event) throw new Error('订阅失败');
    return () => state.unlistens.push(event);
  });
  return { listen, state };
});
vi.mock('@tauri-apps/api/event', () => ({ listen }));

// store 顶层会拉配置/队列/画廊：给最小替身，避免触碰真实 IPC。
vi.mock('../services/api', () => ({
  api: {
    queryQueue: vi.fn(async () => []),
    getGallery: vi.fn(async () => []),
    getImageAiState: vi.fn(async () => ({ providers: [], settings: {}, templates: [] })),
  },
}));
vi.mock('./app.svelte', () => ({
  appStore: { saveBackup: true },
  refreshSnapshot: vi.fn(async () => {}),
  refreshAfterMappingWrite: vi.fn(async () => {}),
  onScopeReset: vi.fn(() => () => {}),
}));
vi.mock('@tauri-apps/plugin-dialog', () => ({
  message: vi.fn(async () => {}),
  confirm: vi.fn(async () => true),
}));

import { api } from '../services/api';
import { initQueueListeners } from './imageai.svelte';

describe('initQueueListeners 失败重试', () => {
  it('listen 失败：撤掉已建立订阅，下次调用可完整重试', async () => {
    await expect(initQueueListeners(() => {})).rejects.toThrow('订阅失败');
    // 第一个订阅（gen:queue:progress）必须撤掉：否则重试后同一事件收两遍
    expect(state.unlistens).toEqual(['gen:queue:progress']);

    state.unlistens.length = 0;
    state.failEvent = null;
    await expect(initQueueListeners(() => {})).resolves.toBeUndefined();
    expect(state.unlistens).toEqual([]); // 成功路径不撤任何订阅
    expect(listen).toHaveBeenCalledTimes(6); // 首次 2 个（第 2 个抛错）+ 重试 4 个
    // 先订阅再回填：成功后才 query 一次全量快照
    await vi.waitFor(() => expect(api.queryQueue).toHaveBeenCalled());
  });
});
