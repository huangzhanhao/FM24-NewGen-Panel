/** 初始化失败可重试与部分订阅回滚（docs/前端分册/01 §12.1）。
 *  旧实现在首个 await 前就置 inited、App 侧也不接 promise：任一 listen 失败即永久留下半个应用。
 *  改动 app.svelte.ts 的 initListeners 前先看这里。 */
import { describe, expect, it, vi } from 'vitest';

const { invoke, listen, unlistens } = vi.hoisted(() => ({
  invoke: vi.fn(async (cmd: string) => (cmd === 'query_logs' ? { items: [] } : null)),
  unlistens: [] as string[],
  listen: vi.fn(async (event: string) => {
    if (event === 'task:progress') throw new Error('订阅失败'); // 第二个订阅失败：留下部分订阅现场
    return () => unlistens.push(event);
  }),
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('@tauri-apps/api/event', () => ({ listen }));

import { initListeners } from './app.svelte';

describe('initListeners 失败重试（§12.1）', () => {
  it('listen 失败：回滚已建立订阅，下次调用可完整重试', async () => {
    await expect(initListeners(async () => {})).rejects.toThrow('订阅失败');
    // 第一个订阅（replace:progress）必须撤掉：否则重试后同一事件收两遍
    expect(unlistens).toEqual(['replace:progress']);

    unlistens.length = 0;
    listen.mockImplementation(async () => () => unlistens.push('x'));
    await expect(initListeners(async () => {})).resolves.toBeUndefined();
    expect(unlistens).toEqual([]); // 成功路径不撤任何订阅
    expect(listen).toHaveBeenCalledTimes(6); // 首次 2 个（第 2 个抛错）+ 重试 4 个
  });
});
