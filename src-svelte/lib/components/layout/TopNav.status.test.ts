/** 四态派生（07 §12.2-1）：顶栏圆点与「就绪 / 进行中 / 受阻 / 失败」的唯一判据。
 *  判据实现在 components/layout/TopNav.svelte 的模块脚本里（只服务顶栏，见该文件顶部说明）。
 *  改动其优先级、或 aiReady 的「本地 ComfyUI 免 Key」分支前先看这里。
 *  纯函数：只读两个 store 的 getter，不碰 DOM，也不需要 jsdom。 */
import { beforeEach, describe, expect, it, vi } from 'vitest';

// app / imageai / ui 顶层都有 Tauri（listen / invoke / emitTo）与 localStorage 的模块副作用；
// 判据本身不碰它们。ui 还要 emitTo，一并做成空函数，避免 mock 工厂缺字段。
const { invoke, listen, emitTo } = vi.hoisted(() => ({
  invoke: vi.fn(),
  listen: vi.fn(),
  emitTo: vi.fn(),
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('@tauri-apps/api/event', () => ({ listen, emitTo }));

import { appStore } from '../../stores/app.svelte';
import { imageaiStore } from '../../stores/imageai.svelte';
import { aiReady, workbenchStatus } from './TopNav.svelte';
import type { AppSnapshot, ImageConfig, IntegrityResult } from '../../types';

const GROUP = 'C:/pack';

function snapshot(over: Partial<AppSnapshot> = {}): AppSnapshot {
  return {
    profiles: [],
    currentProfile: 'P1',
    groups: [],
    currentGroup: GROUP,
    currentRtf: '',
    currentFm: '',
    replacing: false,
    configXml: null,
    packConfigXml: null,
    logPath: '',
    rosterCount: 10,
    rosterKind: null,
    ...over,
  };
}

function imageConfig(kind: 'openai' | 'localcomfyui'): ImageConfig {
  return {
    providers: [{ id: 'p1', kind, name: 'P', baseUrl: '', defaultModel: 'm1', models: [] }],
    settings: {
      defaultProviderId: 'p1',
      historyLimit: 20,
      galleryRecordLimit: 100,
      concurrency: 2,
      namingPattern: '{uid}_{index}',
    },
    templates: [],
  } as ImageConfig;
}

beforeEach(() => {
  appStore.snapshot = snapshot();
  appStore.taskRunning = false;
  appStore.lastResult = '';
  // archiveReady 依赖「探活结论属于当前组且 complete」
  appStore.packProbing = false;
  appStore.packProbeGroup = GROUP;
  appStore.packProbe = {
    standard: 1,
    status: 'complete',
    missing: [],
    extra: [],
    found: 1,
    expectedTotal: 1,
  } as IntegrityResult;

  imageaiStore.config = imageConfig('openai');
  imageaiStore.providerId = 'p1';
  imageaiStore.model = 'm1';
  imageaiStore.keysSet = { p1: true };
  imageaiStore.generating = false;
  imageaiStore.queueRunning = false;
  imageaiStore.queueAutoReplacing = false;
  imageaiStore.queueFinished = null;
});

describe('archive 四态', () => {
  it('前置齐备 → normal', () => {
    expect(workbenchStatus('archive')).toBe('normal');
  });

  it('轻量任务在跑 → running（优先于就绪）', () => {
    appStore.taskRunning = true;
    expect(workbenchStatus('archive')).toBe('running');
  });

  it('未选头像包 → blocked', () => {
    appStore.snapshot = snapshot({ currentGroup: null });
    expect(workbenchStatus('archive')).toBe('blocked');
  });
});

describe('replace 四态', () => {
  it('名单缓存非空 → normal', () => {
    expect(workbenchStatus('replace')).toBe('normal');
  });

  it('上一次替换失败 → failed（直到下一次成功）', () => {
    appStore.lastResult = 'failed';
    expect(workbenchStatus('replace')).toBe('failed');
  });

  it('写盘在跑 → running（优先于 failed）', () => {
    appStore.lastResult = 'failed';
    imageaiStore.queueAutoReplacing = true; // writeBusy() 的另一半
    expect(workbenchStatus('replace')).toBe('running');
  });

  it('No Profile → blocked', () => {
    appStore.snapshot = snapshot({ currentProfile: 'No Profile' });
    expect(workbenchStatus('replace')).toBe('blocked');
  });
});

describe('ai 四态与 aiReady', () => {
  it('模型 + Key + 名单齐备 → normal', () => {
    expect(aiReady()).toBe(true);
    expect(workbenchStatus('ai')).toBe('normal');
  });

  it('本地 ComfyUI 免 Key → normal', () => {
    imageaiStore.config = imageConfig('localcomfyui');
    imageaiStore.keysSet = {};
    expect(aiReady()).toBe(true);
    expect(workbenchStatus('ai')).toBe('normal');
  });

  it('云端服务商缺 Key → blocked', () => {
    imageaiStore.keysSet = {};
    expect(aiReady()).toBe(false);
    expect(workbenchStatus('ai')).toBe('blocked');
  });

  it('队列在跑 → running', () => {
    imageaiStore.queueRunning = true;
    expect(workbenchStatus('ai')).toBe('running');
  });

  it('本批有失败条目 → failed（不是就绪）', () => {
    imageaiStore.queueFinished = { finished: 1, failed: 1, total: 2, batchId: 'b1' };
    expect(workbenchStatus('ai')).toBe('failed');
  });
});
