import { beforeEach, describe, expect, it, vi } from 'vitest';

// store 经 api 调后端做模板渲染/队列提交；单测里整模块替身化，避免触碰 Tauri invoke。
// 替身实现刻意保留「展开默认值」语义，好让断言覆盖 render_prompt 的接线效果；
// addToQueue 模拟后端 add：给条目补发 id、原样返回快照。
vi.mock('../services/api', () => ({
  api: {
    renderPrompt: vi.fn(async (body: string) => ({
      text: body.replace(/\{\{(\w+)\|([^}]*)\}\}/g, '$2'),
      missing: [],
      defaulted: [],
    })),
    // 数据源：按 uid 拼一句可区分的渲染结果（个别用例会 mockResolvedValueOnce 覆盖）
    previewPrompt: vi.fn(async (uid: string) => ({ text: `${uid} 的渲染结果`, missing: [], defaulted: [] })),
    // images 留空：generate 的 blob 加载循环不执行，单张路径无需替身 readImage
    generateImage: vi.fn(async () => ({ images: [] })),
    // 队列增量采集/持久记录载入要读图片字节：给 1 字节替身，避免触碰真实 read_image IPC。
    readImage: vi.fn(async () => new ArrayBuffer(8)),
    saveAndReplace: vi.fn(async () => ({
      image: { id: 'g1', path: '/tmp/x.png', bytes: 1 },
      replaced: true,
    })),
    // 落点预览：默认给一条带池的相对路径（个别用例会覆盖）
    previewSaveTarget: vi.fn(async () => ({ base: 'C:/pack/_generated', rel: 'MENA/u1_1.png' })),
    addToQueue: vi.fn(async (entries: QueueEntry[]) =>
      entries.map((e, i) => ({ ...e, id: `q${i + 1}` })),
    ),
    queryPlayersByUids: vi.fn(async () => []),
    queryQueue: vi.fn(async () => []),
    removeFromQueue: vi.fn(async () => []),
    startQueue: vi.fn(async () => {}),
    cancelQueue: vi.fn(async () => [] as QueueEntry[]),
    // 手动确认写回参数：后端只改排队条目并回全量快照
    updateQueueEntries: vi.fn(async () => [] as QueueEntry[]),
    // 画廊记录：默认空表；个别用例 mockResolvedValueOnce 覆盖
    getGallery: vi.fn(async () => []),
    // loadImageState 拉取配置（默认给一份最小合法配置；用例可覆盖）
    getImageAiState: vi.fn(async () => ({
      providers: [],
      settings: { defaultProviderId: 'openai', historyLimit: 20, galleryRecordLimit: 100, concurrency: 2, namingPattern: '{uid}_{index}' },
      templates: [],
    })),
    // 保存生图设置（生成图保存位置）：回显传入的 settings，便于断言持久化出口。
    saveImageSettings: vi.fn(async (settings: GenSettings) => ({
      providers: [],
      settings,
      templates: [],
    })),
  },
}));

// saveAndReplace / queueStart 读「替换执行」面板共享的备份开关：替身成普通对象即可（store 只读这一个字段）。
vi.mock('./app.svelte', () => ({
  appStore: {
    saveBackup: true,
  },
  // 自动替换开始/收尾事件会刷新快照（驱动 appStore.busy）；单测里只需一个可 await 的替身。
  refreshSnapshot: vi.fn(async () => {}),
  // 写盘成功后的统一刷新出口（自动替换收尾调用）：替身避免依赖真实 get_app_state。
  refreshAfterMappingWrite: vi.fn(async () => {}),
  // 作用域变更钩子注册：本 store 在模块初始化时注册「作废数据源球员」，替身只需可注册。
  onScopeReset: vi.fn(() => () => {}),
}));

// 队列进度/收尾事件：捕获 handler 供用例手动派发（自动替换的作用域守卫经 gen:queue:progress 触发）。
const { eventHandlers } = vi.hoisted(() => ({
  eventHandlers: new Map<string, (e: { payload: unknown }) => void>(),
}));
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async (event: string, handler: (e: { payload: unknown }) => void) => {
    eventHandlers.set(event, handler);
    return () => eventHandlers.delete(event);
  }),
}));

// formatError 只在弹窗侧用到 message；替身避免触碰 Tauri dialog 插件。
vi.mock('@tauri-apps/plugin-dialog', () => ({
  message: vi.fn(async () => {}),
  confirm: vi.fn(async () => true),
}));

import { api } from '../services/api';
import { appStore } from './app.svelte';
import { formatError } from '../ui/dialog';
import {
  applyTemplate,
  buildQueueEntries,
  clearSelection,
  clearSourcePlayer,
  customSizeStart,
  enqueuePlayers,
  ensureGalleryLoaded,
  generate,
  imageaiStore,
  initQueueListeners,
  isRetryableErrorKind,
  loadGalleryRecords,
  loadImageState,
  rerollBorrowed,
  rerollPrompt,
  previewSaveTarget,
  saveAndReplace,
  selectProvider,
  parseSeed,
  selectModel,
  setQueue,
  queueApplyEdits,
  queueBadgeKey,
  queueBorrowForm,
  queueCancel,
  queueClearSelection,
  queueConfirmEntry,
  queueEntryConfig,
  queueFormRequest,
  queuePendingConfirmIds,
  queueRetry,
  queueSelectEntry,
  runningQueueEntry,
  queueStart,
  queueStartIds,
  setSourcePlayer,
  shouldShowRetriedBadge,
  stageOwnerId,
  toggleSelect,
  toggleSelectPage,
  unknownPlaceholders,
  updateSaveSettings,
  validateSizeRules,
  SEED_MAX,
} from './imageai.svelte';
import type { GalleryItem, GenImage, GenSettings, ImageConfig, QueueEntry, QueueFinished } from '../types';

const cfg: ImageConfig = {
  providers: [
    {
      id: 'provA', kind: 'openai', name: 'ProvA', baseUrl: 'http://x/v1', defaultModel: 'm2',
      models: [
        {
          model: 'm2',
          capabilities: {
            sizes: ['768x768'], maxN: 4, supportsQuality: false, supportsSeed: true,
            supportsSteps: false, supportsNegativePrompt: true, supportsResponseFormat: true,
            qualities: [],
          },
        },
      ],
    },
  ],
  settings: { defaultProviderId: 'provA', historyLimit: 20, galleryRecordLimit: 100, concurrency: 2, namingPattern: '{uid}_{index}' },
  templates: [],
};

/** 队列条目工厂：用例只写关心的字段，其余取最小合法默认值（含 req 的逐字段覆盖）。 */
const mkEntry = (
  over: Partial<QueueEntry> = {},
  req: Partial<QueueEntry['req']> = {},
): QueueEntry => ({
  id: 'q1', uid: 'u1', name: '甲',
  req: {
    providerId: 'provA', model: 'm2', prompt: '脸', negativePrompt: '', size: '768x768',
    n: 1, quality: null, seed: null, ...req,
  },
  status: 'queued', images: [], error: '', ...over,
});

describe('image store', () => {
  beforeEach(() => {
    vi.mocked(api.renderPrompt).mockClear();
    vi.mocked(api.addToQueue).mockClear();
    clearSelection();
  });

  it('selectProvider resets model-dependent fields', () => {
    imageaiStore.config = cfg;    imageaiStore.size = 'old';
    imageaiStore.n = 9;
    selectProvider('provA');
    expect(imageaiStore.model).toBe('m2');
    expect(imageaiStore.size).toBe('768x768');
    expect(imageaiStore.n).toBe(1);

    // 预设为空的自由尺寸服务商：起步值取该模型声明的像素下限，不能落 350×350——那是「自定义…」
    // 输入框的起步值，一进这类服务商就开局报红。
    imageaiStore.config = {
      ...cfg,
      providers: [
        ...cfg.providers,
        {
          id: 'provB', kind: 'openai', name: 'ProvB', baseUrl: 'http://x/v1', defaultModel: 'mfree',
          models: [
            {
              model: 'mfree',
              capabilities: {
                sizes: [], maxN: 1, supportsQuality: false, supportsSeed: true,
                supportsSteps: false, supportsNegativePrompt: false, supportsResponseFormat: false,
                qualities: [], sizeRules: { totalMin: 768 * 768 },
              },
            },
          ],
        },
      ],
    };
    selectProvider('provB');
    expect(imageaiStore.size).toBe('768x768');
    // 起步值必须落在该模型的尺寸规则内：否则一进这类服务商卡片就红字。
    expect(imageaiStore.sizeError).toBeNull();
  });

  it('applyTemplate renders placeholders and fills negative', async () => {
    imageaiStore.config = {
      ...cfg,
      templates: [{ id: 't1', name: 'T1', body: '年轻{{gender|男性}}球员', negative: '负向B' }],
    };
    await applyTemplate('t1');
    // 占位符原文不得留在框里——这是 render_prompt 接线的核心断言。
    expect(imageaiStore.prompt).toBe('年轻男性球员');
    expect(imageaiStore.negative).toBe('负向B');
    expect(api.renderPrompt).toHaveBeenCalledWith('年轻{{gender|男性}}球员');
  });

  it('applyTemplate falls back to raw body but still rejects when render fails', async () => {
    imageaiStore.config = { ...cfg, templates: [{ id: 't1', name: 'T1', body: '__FAIL__', negative: '' }] };
    imageaiStore.prompt = '上一个模板的残文';
    vi.mocked(api.renderPrompt).mockRejectedValueOnce(new Error('boom'));
    await expect(applyTemplate('t1')).rejects.toThrow('boom');
    expect(imageaiStore.prompt).toBe('__FAIL__'); // 退回原文，不留残文
  });

  it('save path settings default to generated and persist via updateSaveSettings', async () => {
    imageaiStore.config = cfg;
    expect(imageaiStore.saveMode).toBe('generated');
    expect(imageaiStore.customSaveDir).toBe('');
    const nextSettings = { ...cfg.settings, saveMode: 'formal' as const, customSaveDir: 'D:/out' };
    vi.mocked(api.saveImageSettings).mockResolvedValueOnce({ ...cfg, settings: nextSettings });
    await updateSaveSettings({ saveMode: 'formal', customSaveDir: 'D:/out' });
    expect(api.saveImageSettings).toHaveBeenCalledWith(nextSettings);
    expect(imageaiStore.saveMode).toBe('formal');
    expect(imageaiStore.customSaveDir).toBe('D:/out');
  });
});

describe('queue store', () => {
  beforeEach(() => {
    vi.mocked(api.renderPrompt).mockClear();
    vi.mocked(api.previewPrompt).mockClear();
    vi.mocked(api.addToQueue).mockClear();
    vi.mocked(api.startQueue).mockClear();
    // cancelQueue 用了一次性替身（mockImplementationOnce / mockRejectedValueOnce）：`mockClear()`
    // **不清**once 队列，若某次断言在消费它之前就抛错，残留会泄漏到随后用例。故 reset 后重挂默认实现。
    vi.mocked(api.cancelQueue).mockReset();
    vi.mocked(api.cancelQueue).mockImplementation(async () => []);
    vi.mocked(api.updateQueueEntries).mockReset();
    vi.mocked(api.updateQueueEntries).mockImplementation(async () => []);
    clearSelection();
    imageaiStore.queue = [];
    imageaiStore.queueRunning = false;
    imageaiStore.queueCancelling = false; // 过渡态不得跨用例携带
    imageaiStore.queueProgress = null; // 进度载荷会参与「在跑哪条」的判定，不得跨用例
    // 逐条确认的会话态同样不得跨用例：残留的选中/借用会让下一条用例误判「还需不需要确认」。
    queueClearSelection();
    imageaiStore.queueConfirmedIds = {};
    // 自动替换的会话态同理（收尾汇总不得跨用例）；确认方式回默认全自动。
    imageaiStore.queueAutoConfirm = true;
    imageaiStore.queueAutoReplace = null;
    imageaiStore.queueAutoReplacing = false;
    imageaiStore.queueBatchId = null;
  });

  it('toggleSelect / toggleSelectPage / clearSelection / selectedCount', () => {
    toggleSelect('u1'); // 缺省取反：false → true
    expect(imageaiStore.selectedInTable['u1']).toBe(true);
    toggleSelect('u1'); // 再点取消
    expect(imageaiStore.selectedInTable['u1']).toBeFalsy();
    toggleSelect('u1', true); // 显式传值
    toggleSelectPage(['u2', 'u3'], true);
    expect(imageaiStore.selectedCount).toBe(3);
    // 批量取消只动指定 uid：u3 保留勾选
    toggleSelectPage(['u1', 'u2'], false);
    expect(imageaiStore.selectedCount).toBe(1);
    clearSelection();
    expect(imageaiStore.selectedCount).toBe(0);
  });

  it('buildQueueEntries renders each player from the template and maps workbench params', async () => {
    imageaiStore.config = cfg;
    selectProvider('provA'); // model=m2, size=768x768, n=1, quality=auto, seed=''
    imageaiStore.prompt = '一张{{gender|男性}}脸';
    imageaiStore.negative = '模糊';
    imageaiStore.n = 2;
    imageaiStore.seed = '42';
    const entries = await buildQueueEntries([
      { uid: 'u1', name: '甲' },
      { uid: 'u2', name: '乙' },
    ]);
    expect(entries).toHaveLength(2);
    // 提示词逐球员按模板组装：各行变量不同，框内编辑不参与（占位符原文不得进请求）
    expect(api.previewPrompt).toHaveBeenCalledTimes(2);
    expect(api.renderPrompt).not.toHaveBeenCalled();
    expect(entries[0].req.prompt).toBe('u1 的渲染结果');
    expect(entries[1].req.prompt).toBe('u2 的渲染结果');
    // 字段映射：id 留空由后端补发；quality=auto → null；seed 数字化；uid 透传
    expect(entries[0]).toMatchObject({
      id: '', uid: 'u1', name: '甲', status: 'queued', images: [], error: '',
    });
    expect(entries[0].req).toMatchObject({
      providerId: 'provA', model: 'm2', negativePrompt: '模糊',
      size: '768x768', n: 2, quality: null, seed: 42, uid: 'u1',
    });
  });

  it('buildQueueEntries 逐行携带各自组装挑中的 hairColorCode', async () => {
    imageaiStore.config = cfg;
    selectProvider('provA');
    vi.mocked(api.previewPrompt)
      .mockResolvedValueOnce({ text: 'u1 的金发', missing: [], defaulted: [], hairColorCode: 3 })
      .mockResolvedValueOnce({ text: 'u2 的金发', missing: [], defaulted: [], hairColorCode: 9 });
    const entries = await buildQueueEntries([
      { uid: 'u1', name: '甲' },
      { uid: 'u2', name: '乙' },
    ]);
    expect(entries[0].req.hairColorCode).toBe(3);
    expect(entries[1].req.hairColorCode).toBe(9);
  });

  it('buildQueueEntries rejects when model is missing', async () => {
    imageaiStore.config = cfg;
    imageaiStore.model = '';
    await expect(buildQueueEntries([{ uid: 'u1', name: '甲' }])).rejects.toThrow();
  });

  it('enqueuePlayers submits entries and stores backend snapshot', async () => {
    imageaiStore.config = cfg;
    selectProvider('provA');
    imageaiStore.prompt = '脸';
    const n = await enqueuePlayers([{ uid: 'u9', name: '丙' }]);
    expect(n).toBe(1);
    expect(api.addToQueue).toHaveBeenCalledTimes(1);
    // 后端补发的 id 随快照写回 store——前端以此 id 定位移除/取消
    expect(imageaiStore.queue).toHaveLength(1);
    expect(imageaiStore.queue[0].id).toBe('q1');
    expect(imageaiStore.queue[0].status).toBe('queued');
  });

  it('setQueue derives queueRunning from the snapshot', () => {
    setQueue([mkEntry({ status: 'running' })]);
    expect(imageaiStore.queueRunning).toBe(true);
    setQueue([mkEntry({ status: 'queued' })]);
    expect(imageaiStore.queueRunning).toBe(false);
  });

  it('runningQueueEntry / queueEntryConfig：只读视图取到在跑那条的配置', () => {
    // 无 running → null；有 → 返回那一条（串行下至多一条）
    setQueue([mkEntry({ id: 'q1' }), mkEntry({ id: 'q2', status: 'success' })]);
    expect(runningQueueEntry()).toBeNull();
    const running = mkEntry({ id: 'q3', status: 'running' });
    setQueue([mkEntry({ id: 'q1' }), running]);
    expect(runningQueueEntry()?.id).toBe('q3');

    // 快照滞后（120ms 节流）时，用进度事件里的 entryId 兜底：换条瞬间也要指到新那条
    setQueue([mkEntry({ id: 'q1' })]); // 快照里还没有 running（正是要覆盖的滞后形态）
    imageaiStore.queueProgress = { status: 'running', current: 0, total: 2, uid: 'q1', entryId: 'q1', stage: 'submitting' };
    expect(runningQueueEntry()?.id).toBe('q1');
    // 终态事件（非 running）不参与兜底
    imageaiStore.queueProgress = { status: 'success', current: 1, total: 2, uid: 'q1', entryId: 'q1' };
    expect(runningQueueEntry()).toBeNull();

    // 配置摘要只列非空参数：默认项不该冒出 seed/steps 之类的空值
    expect(queueEntryConfig(running)).toBe('provA/m2 · 768x768 · 1 张');
    expect(
      queueEntryConfig(
        mkEntry({ id: 'q4', status: 'running' }, { seed: 42, steps: 30, quality: 'hd', callMode: 'async', n: 2 }),
      ),
    ).toBe('provA/m2 · 768x768 · 2 张 · quality hd · seed 42 · steps 30 · async');
  });

  it('queueStartIds：勾选优先，未勾选才跑全部排队条目', () => {
    const entries = [
      mkEntry({ id: 'q1' }), mkEntry({ id: 'q2' }), mkEntry({ id: 'q3' }), mkEntry({ id: 'q4', status: 'running' }),
    ];
    // 有勾选：只取勾选的排队条目（勾选里的非排队条目被排除）
    expect(queueStartIds(entries, { q1: true, q2: true, q4: true })).toEqual(['q1', 'q2']);
    // 一条都没勾：跑全部排队条目（不含运行中/终态）
    expect(queueStartIds(entries, {})).toEqual(['q1', 'q2', 'q3']);
    // 只勾了非排队条目：同样回落到全部排队条目，避免出现「点了启动却什么都没跑」
    expect(queueStartIds(entries, { q4: true })).toEqual(['q1', 'q2', 'q3']);
  });

  it('queueStart 把自动替换口径与备份开关随启动交给后端固化', async () => {
    setQueue([mkEntry({ id: 'q1' }), mkEntry({ id: 'q2' }), mkEntry({ id: 'q3', status: 'success' })]);
    imageaiStore.queueAutoConfirm = true; // 全自动 = 收尾整批自动替换（后端执行）
    await queueStart(); // 不勾选 = 跑全部排队条目；备份开关读替身 appStore.saveBackup = true
    // 第四个参数是前端生成的批次关联 id：事件会原样带回，用于丢弃旧批事件
    expect(api.startQueue).toHaveBeenCalledWith(undefined, true, true, expect.any(String));
    const firstBatchId = imageaiStore.queueBatchId;
    expect(firstBatchId).toBeTruthy();
    // 运行中再改确认方式：只影响下一批（本批口径已随后端在启动那一刻固化）
    imageaiStore.queueAutoConfirm = false;
    await queueStart(['q1']);
    expect(api.startQueue).toHaveBeenLastCalledWith(['q1'], false, true, expect.any(String));
    expect(imageaiStore.queueBatchId).not.toBe(firstBatchId);
  });

  it('gen:queue:autoreplace 按批次 id 丢弃旧批事件，并驱动写入态/汇总', async () => {
    const onError = vi.fn();
    await initQueueListeners(onError); // 进程级订阅（幂等）：handler 已入 eventHandlers
    await queueStart(); // 设定当前批次 id（事件关联的唯一判据）
    const batchId = imageaiStore.queueBatchId!;
    // 开始写盘：前端进入写入态（即使快照尚未刷新到 replacing，切档/保存也已被禁用）
    eventHandlers.get('gen:queue:autoreplace:start')!({ payload: { batchId } });
    expect(imageaiStore.queueAutoReplacing).toBe(true);
    // 上一批迟到的汇总：必须丢弃，不能清掉本批写入态、也不能写进汇总行
    eventHandlers.get('gen:queue:autoreplace')!({
      payload: { batchId: 'stale-batch', summary: { total: 9, applied: 9, missed: 0, failed: 0 } },
    });
    expect(imageaiStore.queueAutoReplacing).toBe(true);
    expect(imageaiStore.queueAutoReplace).toBeNull();
    // 本批汇总：正常落库并退出写入态
    eventHandlers.get('gen:queue:autoreplace')!({
      payload: { batchId, summary: { total: 3, applied: 2, missed: 1, failed: 0 } },
    });
    expect(imageaiStore.queueAutoReplacing).toBe(false);
    expect(imageaiStore.queueAutoReplace).toEqual({ total: 3, applied: 2, missed: 1, failed: 0 });
    // 0 条可写：仍要退出写入态，但不展示 0/0 汇总行
    eventHandlers.get('gen:queue:autoreplace:start')!({ payload: { batchId } });
    eventHandlers.get('gen:queue:autoreplace')!({
      payload: { batchId, summary: { total: 0, applied: 0, missed: 0, failed: 0 } },
    });
    expect(imageaiStore.queueAutoReplacing).toBe(false);
    expect(imageaiStore.queueAutoReplace).toBeNull();
    // 新一批开始：换 id 并收起上一轮汇总；旧 id 的事件不再被接受
    const oldBatchId = batchId;
    await queueStart();
    expect(imageaiStore.queueBatchId).not.toBe(oldBatchId);
    expect(imageaiStore.queueAutoReplace).toBeNull();
    expect(imageaiStore.queueAutoReplacing).toBe(false);
    eventHandlers.get('gen:queue:autoreplace')!({
      payload: { batchId: oldBatchId, summary: { total: 3, applied: 3, missed: 0, failed: 0 } },
    });
    expect(imageaiStore.queueAutoReplace).toBeNull();
  });

  it('queueBadgeKey：已取消（failed+cancelled）与失败分开成两档', () => {
    expect(queueBadgeKey(mkEntry())).toBe('queued');
    expect(queueBadgeKey(mkEntry({ status: 'running' }))).toBe('running');
    expect(queueBadgeKey(mkEntry({ status: 'success' }))).toBe('success');
    // 用户取消与真失败在数据上同为 failed，徽标必须分开（否则取消会被显示成「失败」）。
    expect(queueBadgeKey(mkEntry({ status: 'failed' }))).toBe('failed');
    expect(queueBadgeKey(mkEntry({ status: 'failed', errorKind: 'cancelled' }))).toBe('cancelled');
  });

  it('queueApplyEdits 用后端返回的全量快照整份替换本地队列（queueAutoConfirm 默认全自动）', async () => {
    expect(imageaiStore.queueAutoConfirm).toBe(true);
    const before = mkEntry();
    setQueue([before]);
    const edited: QueueEntry = { ...before, req: { ...before.req, prompt: '改过的提示词' } };
    vi.mocked(api.updateQueueEntries).mockResolvedValueOnce([edited]);
    await queueApplyEdits([{ id: before.id, req: edited.req }]);
    // 入参形状是 IPC 契约（id + 完整 req），改动一条不顺手改别的字段
    expect(vi.mocked(api.updateQueueEntries)).toHaveBeenCalledWith([{ id: 'q1', req: edited.req }]);
    expect(imageaiStore.queue).toEqual([edited]);
  });

  it('queueBorrowForm：把该行参数直接灌入原表单；换行直接覆盖（不留备份）', () => {
    imageaiStore.config = cfg;
    selectProvider('provA');
    // 用户自己的工作台编辑：借用时被该行参数直接覆盖（约定：切行=直接覆盖，不做备份）
    imageaiStore.prompt = '用户自己的提示词';
    imageaiStore.negative = '用户负向';
    imageaiStore.n = 3;
    imageaiStore.seed = '7';
    imageaiStore.promptDirty = false;
    const mk = (id: string, req: Partial<QueueEntry['req']>) => mkEntry(
      { id, uid: `u-${id}`, name: `球员${id}` },
      {
        prompt: '甲的脸', negativePrompt: '模糊', n: 2, quality: 'high', seed: 42,
        callMode: 'sync', templateId: 't1', ...req,
      },
    );
    setQueue([mk('q1', {}), mk('q2', { quality: null, prompt: '乙的脸' })]);

    expect(queueBorrowForm('q1')).toBe(true);
    expect(imageaiStore.queueBorrowing).toBe(true);
    expect(imageaiStore.queueSelectedId).toBe('q1');
    // 逐条映射（数值参数一律字符串化：表单里是字符串输入框）
    expect(imageaiStore).toMatchObject({
      providerId: 'provA', model: 'm2', templateId: 't1', prompt: '甲的脸', negative: '模糊',
      size: '768x768', n: 2, quality: 'high', seed: '42', steps: '', guidance: '',
      callMode: 'sync', promptExtend: true, watermark: false, enableThinking: true,
      promptExtendMode: 'direct', outputFormat: 'png',
    });
    // 该行文本已定稿 → 标 dirty，重掷不得再用后端组装结果覆盖它
    expect(imageaiStore.promptDirty).toBe(true);

    // 换行：直接覆盖表单（上一行没点确认，改动随之丢弃）；没有任何快照可回流
    queueBorrowForm('q2');
    expect(imageaiStore.queueSelectedId).toBe('q2');
    expect(imageaiStore.prompt).toBe('乙的脸');
    // quality=null 回落 'auto'（提交时再映射回 null）
    expect(imageaiStore.quality).toBe('auto');
    expect(imageaiStore.seed).toBe('42');
    // 用户原本那份编辑已被覆盖，不会自己回来
    expect(imageaiStore.prompt).not.toBe('用户自己的提示词');

    // 不存在的 id / 非排队条目 → 清选中、退出借用态，返回 false
    expect(queueBorrowForm('gone')).toBe(false);
    expect(imageaiStore.queueBorrowing).toBe(false);
    expect(imageaiStore.queueSelectedId).toBeNull();
  });

  it('queueConfirmEntry：从当前表单组装 req 写回 → 快照整份替换 → 打上已确认标记', async () => {
    imageaiStore.config = cfg;
    selectProvider('provA');
    const before = mkEntry({}, { prompt: '甲的脸', uid: 'u1', name: '甲', templateId: 't1' });
    setQueue([before]);
    queueBorrowForm('q1');
    // 用户在借用来的原表单里改：提示词与 seed
    imageaiStore.prompt = '确认后的脸';
    imageaiStore.seed = '42';
    // 借用期间换了模板：提示词已被新模板重渲染 → 写回的 templateId 必须跟着表单走，
    // 否则画廊记录会把这段文本记到旧模板名下。
    imageaiStore.templateId = 't2';
    const edited: QueueEntry = { ...before, req: { ...before.req, prompt: '确认后的脸', seed: 42 } };
    vi.mocked(api.updateQueueEntries).mockResolvedValueOnce([edited]);
    await queueConfirmEntry('q1');
    // 写回的是表单值（quality 'auto' → null、seed '42' → 42、templateId 取表单），身份字段从条目续上
    expect(vi.mocked(api.updateQueueEntries)).toHaveBeenCalledWith([
      {
        id: 'q1',
        req: expect.objectContaining({
          prompt: '确认后的脸', quality: null, seed: 42, size: '768x768', n: 1,
          uid: 'u1', name: '甲', templateId: 't2',
        }),
      },
    ]);
    expect(imageaiStore.queue).toEqual([edited]); // 后端返回的全量快照整份替换本地镜像
    expect(imageaiStore.queueConfirmedIds['q1']).toBe(true);

    // 未借用该条时用条目自带的 req：避免「改了 A 却确认 B」把 B 的参数当表单值写回
    queueClearSelection();
    vi.mocked(api.updateQueueEntries).mockClear();
    vi.mocked(api.updateQueueEntries).mockResolvedValueOnce([edited]);
    await queueConfirmEntry('q1');
    expect(vi.mocked(api.updateQueueEntries)).toHaveBeenCalledWith([{ id: 'q1', req: edited.req }]);

    // caps 支持 steps/guidance 时必须照发（能力位若读错会退化成 null，把参数静默丢掉）
    imageaiStore.config = {
      ...cfg,
      providers: [
        {
          ...cfg.providers[0],
          models: [
            ...cfg.providers[0].models,
            {
              model: 'm3',
              capabilities: {
                ...cfg.providers[0].models[0].capabilities,
                supportsSteps: true,
                supportsGuidance: true,
              },
            },
          ],
        },
      ],
    };
    const sampling = mkEntry(
      { id: 'q2', uid: 'u2', name: '乙' },
      { model: 'm3', prompt: '乙的脸', steps: 30, guidance: 3.5 },
    );
    setQueue([sampling]);
    queueBorrowForm('q2');
    // 表单里是字符串，组装回去仍是数字（不是 null）——这是「参数照发」的唯一判据
    expect(imageaiStore).toMatchObject({ steps: '30', guidance: '3.5' });
    expect(queueFormRequest()).toMatchObject({ steps: 30, guidance: 3.5 });
    vi.mocked(api.updateQueueEntries).mockClear();
    vi.mocked(api.updateQueueEntries).mockResolvedValueOnce([sampling]);
    await queueConfirmEntry('q2');
    expect(vi.mocked(api.updateQueueEntries)).toHaveBeenCalledWith([
      { id: 'q2', req: expect.objectContaining({ steps: 30, guidance: 3.5 }) },
    ]);
  });

  it('queueClearSelection：只清选中，不回滚表单（刻意取舍，不是漏做）', () => {
    imageaiStore.config = cfg;
    selectProvider('provA');
    imageaiStore.prompt = '用户自己的提示词';
    imageaiStore.negative = '用户负向';
    imageaiStore.size = '512x512';
    imageaiStore.n = 4;
    imageaiStore.seed = '9';
    imageaiStore.promptDirty = false;
    const entry = mkEntry({}, { prompt: '甲的脸' });
    setQueue([entry]);
    queueSelectEntry('q1');
    expect(imageaiStore.queueBorrowing).toBe(true);
    // 借用期间表单已切成该行的值
    expect(imageaiStore).toMatchObject({ size: '768x768', n: 1, seed: '', steps: '', guidance: '' });
    queueClearSelection();
    expect(imageaiStore.queueSelectedId).toBeNull();
    expect(imageaiStore.queueBorrowing).toBe(false);
    // 表单**不回滚**：停在该行的参数上；用户原来的编辑不会自己回来（要恢复得自己改回去）。
    expect(imageaiStore).toMatchObject({
      providerId: 'provA', model: 'm2', prompt: '甲的脸', negative: '', size: '768x768', n: 1, seed: '',
    });
    // 传 null / 失效 id（快照里已没有这条）同样收口
    queueSelectEntry('gone');
    expect(imageaiStore.queueSelectedId).toBeNull();
    expect(imageaiStore.queueBorrowing).toBe(false);

    // 该行入队后服务商/模型已从配置里删改：拒绝借用（能力位未知时按「不支持」处理会把参数清空），
    // 表单保持原样、不进借用态，由调用方提示用户
    imageaiStore.prompt = '用户自己的提示词';
    setQueue([{ ...entry, id: 'q9', req: { ...entry.req, providerId: 'gone-provider' } }]);
    expect(queueBorrowForm('q9')).toBe(false);
    expect(imageaiStore.queueBorrowing).toBe(false);
    expect(imageaiStore.queueSelectedId).toBeNull();
    expect(imageaiStore.prompt).toBe('用户自己的提示词'); // 没有被那条的提示词污染
    setQueue([{ ...entry, id: 'q8', req: { ...entry.req, model: 'gone-model' } }]);
    expect(queueBorrowForm('q8')).toBe(false);
    expect(imageaiStore.queueBorrowing).toBe(false);
  });

  it('queuePendingConfirmIds：只挑未确认的，顺序按 entries，忽略不在这批/已不在队列的 id', () => {
    const entries = ['q1', 'q2', 'q3', 'q4'].map((id) => mkEntry({ id }));
    // 勾选 3 条、确认 1 条 → 另 2 条待确认（顺序按 entries，与勾选顺序无关）
    imageaiStore.queueConfirmedIds = { q2: true };
    expect(queuePendingConfirmIds(entries, ['q3', 'q1', 'q2'])).toEqual(['q1', 'q3']);
    // 不存在于 entries 的 id（快照已刷新掉）忽略
    expect(queuePendingConfirmIds(entries, ['qGone', 'q1'])).toEqual(['q1']);
    // 全确认 → 空数组（启动放行）
    imageaiStore.queueConfirmedIds = { q1: true, q2: true, q3: true };
    expect(queuePendingConfirmIds(entries, ['q1', 'q2', 'q3'])).toEqual([]);
  });

  it('queueCancel 套用后端快照（排队中→已取消、在跑保留生成中）并管理「取消中」', async () => {
    const running = mkEntry({ status: 'running' });
    const queued = mkEntry({ id: 'q2', uid: 'u2', name: '乙' });

    // ① 取消：后端把「未提交」的条目当场落成终态，在跑那条原样返回；前端直接用返回值刷新，
    //    不必等执行中那条收尾时才有事件（否则用户会一直看到「排队中」）。
    setQueue([running, queued]);
    expect(imageaiStore.queueRunning).toBe(true);
    vi.mocked(api.cancelQueue).mockResolvedValueOnce([
      running,
      { ...queued, status: 'failed', error: '已取消', errorKind: 'cancelled' },
    ]);
    await queueCancel();
    expect(vi.mocked(api.cancelQueue)).toHaveBeenCalled();
    expect(imageaiStore.queueCancelling).toBe(true);
    // 已取消 ≠ 失败：数据上是 failed + errorKind=cancelled，标签另有映射。
    expect(imageaiStore.queue[1].status).toBe('failed');
    expect(imageaiStore.queue[1].errorKind).toBe('cancelled');
    // 已提交的那条继续「生成中」，不被取消口径改写。
    expect(imageaiStore.queue[0].status).toBe('running');

    // ② 快照里已无 running（在跑那条也收尾）→ 过渡态结束
    setQueue([]);
    expect(imageaiStore.queueRunning).toBe(false);
    expect(imageaiStore.queueCancelling).toBe(false);

    // ③ 竞态：`gen:queue:finished` 恰好落在 cancelQueue 的 await 窗口内（handler 写 false）。
    //    旧写法「先 await 再置位」会把它覆盖回 true，此后无事件 → 按钮永久 disabled。
    setQueue([running]);
    vi.mocked(api.cancelQueue).mockImplementationOnce(async () => {
      imageaiStore.queueCancelling = false;
      return [running];
    });
    await queueCancel();
    expect(imageaiStore.queueCancelling).toBe(false);

    // ④ 失败回滚（catch 分支）：请求失败必须收回过渡态并抛错，否则用户看到「取消中」却什么都没发生。
    vi.mocked(api.cancelQueue).mockRejectedValueOnce(new Error('后端拒绝'));
    await expect(queueCancel()).rejects.toThrow('后端拒绝');
    expect(imageaiStore.queueCancelling).toBe(false);

    // ⑤ 新一批开始同样复位，上一轮的取消态不得带进来
    await queueStart();
    expect(imageaiStore.queueCancelling).toBe(false);
  });
});

describe('数据源与保存并替换', () => {
  beforeEach(() => {
    vi.mocked(api.renderPrompt).mockClear();
    vi.mocked(api.previewPrompt).mockClear();
    vi.mocked(api.generateImage).mockClear();
    vi.mocked(api.saveAndReplace).mockClear();
    vi.mocked(api.previewSaveTarget).mockClear();
    clearSourcePlayer();
    imageaiStore.config = cfg;
    selectProvider('provA'); // model=m2, size=768x768, n=1, quality=auto, seed=''
    imageaiStore.templateId = 'tpl1';
    imageaiStore.prompt = '一张{{gender|男性}}脸';
  });

  /** 选人会让 store 异步组装并回填一次输入框；用例统一经此选人，并清掉这第一跳的调用计数，
   *  后续断言只统计用例自己触发的调用。 */
  async function pickSource(uid: string, name: string) {
    setSourcePlayer(uid, name);
    await new Promise((r) => setTimeout(r, 0));
    vi.mocked(api.previewPrompt).mockClear();
  }

  it('setSourcePlayer assembles into the box / clearSourcePlayer resets it', async () => {
    await pickSource('u1', '甲');
    expect(imageaiStore.sourcePlayer).toEqual({ uid: 'u1', name: '甲' });
    expect(imageaiStore.prompt).toBe('u1 的渲染结果'); // 选人即组装回填
    expect(imageaiStore.promptDirty).toBe(false);
    clearSourcePlayer();
    expect(imageaiStore.sourcePlayer).toBeNull();
  });

  it('组装结果的 defaulted 落到 promptDefaults（默认值兜底提示）', async () => {
    // 后端把「用了模板默认值」的键单独报回：前端只做提示，不拦生成（旧实现会把它们当缺失）。
    vi.mocked(api.previewPrompt).mockResolvedValueOnce({
      text: '效力于职业联赛的前锋', missing: [], defaulted: ['career'],
    });
    await pickSource('u1', '甲');
    expect(imageaiStore.promptDefaults).toEqual(['career']);
  });

  it('generate with a source player rerolls via previewPrompt and writes the result back', async () => {
    await pickSource('u1', '甲');
    vi.mocked(api.previewPrompt).mockResolvedValueOnce({ text: '甲的专属提示词', missing: [], defaulted: [] });
    await generate();
    expect(api.previewPrompt).toHaveBeenCalledWith('u1', 'tpl1');
    expect(api.renderPrompt).not.toHaveBeenCalled(); // 数据源模式不走手填渲染链
    expect(vi.mocked(api.generateImage).mock.calls[0][0].prompt).toBe('甲的专属提示词');
    // 组装结果回填输入框：所见即所发
    expect(imageaiStore.prompt).toBe('甲的专属提示词');
  });

  it('未知发色时组装挑中的 hairColorCode 随本次生成请求下发（不各挑各的）', async () => {
    await pickSource('u1', '甲');
    vi.mocked(api.previewPrompt).mockResolvedValueOnce({
      text: '一头金色的甲', missing: [], defaulted: [], hairColorCode: 7,
    });
    await generate();
    expect(imageaiStore.hairColorCode).toBe(7);
    expect(vi.mocked(api.generateImage).mock.calls[0][0].hairColorCode).toBe(7);
  });

  it('generate sends the hand-edited box text verbatim instead of rerolling', async () => {
    await pickSource('u1', '甲');
    imageaiStore.prompt = '我手改过的提示词';
    imageaiStore.promptDirty = true;
    await generate();
    // 改过就不重掷：以框内文本为准，不再向后端要一套新随机细节
    expect(api.previewPrompt).not.toHaveBeenCalled();
    expect(vi.mocked(api.generateImage).mock.calls[0][0].prompt).toBe('我手改过的提示词');
    expect(imageaiStore.promptDirty).toBe(false);
  });

  it('rerollPrompt reassembles from the source and covers hand edits', async () => {
    await pickSource('u1', '甲');
    imageaiStore.prompt = '我手改过的提示词';
    imageaiStore.promptDirty = true;
    vi.mocked(api.previewPrompt).mockResolvedValueOnce({ text: '重掷后的新组合', missing: [], defaulted: [] });
    rerollPrompt();
    await new Promise((r) => setTimeout(r, 0));
    expect(api.previewPrompt).toHaveBeenCalledWith('u1', 'tpl1');
    expect(imageaiStore.prompt).toBe('重掷后的新组合');
    expect(imageaiStore.promptDirty).toBe(false); // 覆盖手改后回到「未编辑」态
  });

  it('rerollPrompt is a no-op without a source player', async () => {
    clearSourcePlayer();
    rerollPrompt();
    await new Promise((r) => setTimeout(r, 0));
    expect(api.previewPrompt).not.toHaveBeenCalled();
  });

  it('generate with a source player rejects when placeholders are missing', async () => {
    await pickSource('u1', '甲');
    vi.mocked(api.previewPrompt).mockResolvedValueOnce({ text: '', missing: ['skinCode'], defaulted: [] });
    await expect(generate()).rejects.toThrow('占位符未填充：skinCode');
    expect(api.generateImage).not.toHaveBeenCalled(); // missing 不得原文送进 API
  });

  it('generate without a source player keeps the manual renderPrompt flow', async () => {
    await generate();
    expect(api.renderPrompt).toHaveBeenCalledWith('一张{{gender|男性}}脸');
    expect(api.previewPrompt).not.toHaveBeenCalled();
  });

  it('buildQueueEntries rejects when a per-row preview reports missing placeholders', async () => {
    await pickSource('u0', '源');
    vi.mocked(api.previewPrompt).mockResolvedValueOnce({ text: 'x', missing: ['skinCode'], defaulted: [] });
    await expect(buildQueueEntries([{ uid: 'u1', name: '甲' }])).rejects.toThrow(
      '占位符未填充：skinCode',
    );
  });

  it('saveAndReplace passes the source uid, the shared backup switch and the confirmed relative path', async () => {
    setSourcePlayer('u1', '甲');
    await saveAndReplace('img1');
    // 省略 relTarget：后端按球员所属池自动落点
    expect(api.saveAndReplace).toHaveBeenCalledWith('img1', 'u1', true, undefined, undefined, undefined);
    (appStore as unknown as { saveBackup: boolean }).saveBackup = false; // 关掉共享备份开关
    await saveAndReplace('img2', 'MENA/custom.png');
    expect(api.saveAndReplace).toHaveBeenLastCalledWith('img2', 'u1', false, 'MENA/custom.png', undefined, undefined);
    (appStore as unknown as { saveBackup: boolean }).saveBackup = true; // 还原，不污染其它用例
    // 弹窗确认过的备份开关与作用域必须原样带给后端（后端据此在写锁内比对档/组）
    await saveAndReplace('img3', 'MENA/p.png', 'u1', '甲', { backup: false, profile: 'P1', group: 'G1' });
    expect(api.saveAndReplace).toHaveBeenLastCalledWith('img3', 'u1', false, 'MENA/p.png', 'P1', 'G1');
  });

  it('previewSaveTarget asks for the current source uid', async () => {
    setSourcePlayer('u1', '甲');
    await expect(previewSaveTarget()).resolves.toEqual({
      base: 'C:/pack/_generated',
      rel: 'MENA/u1_1.png',
    });
    expect(api.previewSaveTarget).toHaveBeenCalledWith('u1', null);
    // 传了图片 id：后端按该图的画廊记录回查本次生成发色码（预览与保存同一落点）。
    await previewSaveTarget('u1', 'img1');
    expect(api.previewSaveTarget).toHaveBeenLastCalledWith('u1', 'img1');
  });

  it('rerollBorrowed 只回填当前借用行：切行或退出借用后丢弃结果', async () => {
    const mk = (id: string) => mkEntry({ id, uid: id }); // uid 与 id 同名：断言里直接读得到是「哪一行」的渲染结果
    setQueue([mk('q1'), mk('q2')]);
    imageaiStore.queueBorrowing = true;
    imageaiStore.queueSelectedId = 'q1';

    // 借用的 q1 → 按 q1 重掷：回填并复位 dirty
    imageaiStore.prompt = '旧文本';
    await rerollBorrowed('q1');
    expect(imageaiStore.prompt).toBe('q1 的渲染结果');
    expect(imageaiStore.promptDirty).toBe(false);

    // 借用的是 q1，却按 q2 重掷：结果必须丢弃，不能把别人的词写进这一行
    imageaiStore.prompt = '手改';
    await rerollBorrowed('q2');
    expect(imageaiStore.prompt).toBe('手改');

    // 退出借用后一律不回填
    imageaiStore.queueBorrowing = false;
    await rerollBorrowed('q1');
    expect(imageaiStore.prompt).toBe('手改');

    imageaiStore.queueSelectedId = null; // 复原，不污染其它用例
    setQueue([]);
  });

  it('保存类调用都要求数据源球员', async () => {
    await expect(saveAndReplace('img1')).rejects.toThrow();
    await expect(previewSaveTarget()).rejects.toThrow();
    expect(api.saveAndReplace).not.toHaveBeenCalled();
    expect(api.previewSaveTarget).not.toHaveBeenCalled();
  });
});

describe('万相 V2 参数：自由尺寸校验与队列重试', () => {
  const wan25Rules = {
    totalMin: 1280 * 1280,
    totalMax: 1440 * 1440,
    ratioMin: 0.25,
    ratioMax: 4,
  };

  it('validateSizeRules 接受官方约束内尺寸（x 与 * 两种分隔符）', () => {
    expect(validateSizeRules('1280*1280', wan25Rules)).toBeNull();
    expect(validateSizeRules('768x2700', wan25Rules)).toBeNull();
  });

  it('validateSizeRules 拒绝总像素/比例/格式违规', () => {
    expect(validateSizeRules('1024*1024', wan25Rules)).not.toBeNull();
    expect(validateSizeRules('768*3100', wan25Rules)).not.toBeNull();
    expect(validateSizeRules('abc', wan25Rules)).not.toBeNull();
  });

  it('validateSizeRules 单边规则（wan2.2：512–1440）', () => {
    expect(validateSizeRules('512*1440', { minSide: 512, maxSide: 1440 })).toBeNull();
    expect(validateSizeRules('500*1024', { minSide: 512, maxSide: 1440 })).not.toBeNull();
    expect(validateSizeRules('1024*1441', { minSide: 512, maxSide: 1440 })).not.toBeNull();
  });

  it('customSizeStart：起步值直接取模型声明的像素下限，不再写死 350×350', () => {
    // 总像素下限开方 = 最小合法正方形边长：火山 5.0 Pro/Flash 921600 = 960²
    const volcanoPro = { totalMin: 921_600, totalMax: 4_624_220, ratioMin: 1 / 16, ratioMax: 16 };
    expect(customSizeStart(volcanoPro)).toEqual([960, 960]);
    expect(customSizeStart({ totalMin: 3_686_400, totalMax: 16_777_216 })).toEqual([1920, 1920]); // 火山 Lite/4.5
    expect(customSizeStart({ totalMin: 768 * 768, totalMax: 4096 * 4096 })).toEqual([768, 768]); // 万相 2.7
    // 只声明单边下限（万相 2.2）时用单边下限
    expect(customSizeStart({ minSide: 512, maxSide: 1440 })).toEqual([512, 512]);
    // 无任何像素下限（自建 OpenAI 兼容服务）：保持历史字面量
    expect(customSizeStart(null)).toEqual([350, 350]);
    expect(customSizeStart({ totalMin: 0, minSide: 0 })).toEqual([350, 350]);
    // 起步值必须落在规则内——否则「一点自定义就吃红线」的老毛病会以新形式回来
    const [w, h] = customSizeStart(volcanoPro);
    expect(validateSizeRules(`${w}x${h}`, volcanoPro)).toBeNull();
  });

  it('fitSizeToModel（selectModel 端到端）：跨形态归位、同形态与混排沿用、自由尺寸与脏值兜底', () => {
    // 预设照抄真实服务商的能力位口径（别造假形态，否则测的是假想模型）：
    // 纯档位＝火山 Seedream（1K/1.5K/2K）、纯像素＝百炼 z-image、
    // 混排＝万相 2.7（dashscope 的 wan27_caps 是 tiers.chain(pixels)，档位串与官方推荐像素值共存）。
    const base = {
      maxN: 1, supportsQuality: false, supportsSeed: true, supportsSteps: false,
      supportsNegativePrompt: true, supportsResponseFormat: false, qualities: [] as string[],
    };
    imageaiStore.config = {
      ...cfg,
      providers: [{
        id: 'px', kind: 'openai', name: 'PX', baseUrl: 'http://x/v1', defaultModel: 'm-pixel',
        models: [
          { model: 'm-pixel', capabilities: { ...base, sizes: ['1024x1024', '1664x928'] } },
          { model: 'm-tier', capabilities: { ...base, sizes: ['1K', '1.5K', '2K'] } },
          { model: 'm-mixed', capabilities: { ...base, sizes: ['1K', '2K', '4K', '4096*4096', '4096*2304'] } },
          // 自由尺寸模型：有像素下限（万相 2.7 的真实规则）与完全没有规则（自建 OpenAI 兼容）两种
          {
            model: 'm-free-rules',
            capabilities: { ...base, sizes: [], sizeRules: { totalMin: 768 * 768, totalMax: 4096 * 4096, ratioMin: 1 / 8, ratioMax: 8 } },
          },
          { model: 'm-free-norules', capabilities: { ...base, sizes: [], sizeRules: null } },
        ],
      }],
    };
    imageaiStore.providerId = 'px';
    /** 走真实调用路径：设好「切换前」的尺寸 → selectModel → 读回归位结果。 */
    const fit = (size: string, model: string) => {
      imageaiStore.size = size;
      selectModel(model);
      return imageaiStore.size;
    };

    // 1) 档位串 → 纯像素模型：必须换成该模型能收的像素预设（不换就是发 1K 让厂商 400）
    expect(fit('1K', 'm-pixel')).toBe('1024x1024');
    // 2) 像素 → 纯档位模型：反向同理
    expect(fit('1024x1024', 'm-tier')).toBe('1K');
    // 3) 混排模型（万相 2.7）两个方向都不归位：档位串与像素值它都认
    expect(fit('1K', 'm-mixed')).toBe('1K');
    // 不在预设里、但形态被接受（万相允许自定义宽*高）→ 原样保留。这条锁住「按整份预设判形态」：
    // 若改成只看 presets[0]（='1K'），这里会被误归位成 '1K'，用户自选的合法尺寸凭空丢失。
    expect(fit('2048*2048', 'm-mixed')).toBe('2048*2048');
    // 4) 同形态不在预设也保留：像素模型之间互切，用户自定义的 1328x1328 不动（既有设计）
    expect(fit('1328x1328', 'm-pixel')).toBe('1328x1328');
    // 5) sizes 空 + 声明了像素下限：档位串按该下限推出正方形（万相 2.7 下限 768²）
    expect(fit('1K', 'm-free-rules')).toBe('768x768');
    // 6) sizes 空 + 无任何规则：兜底 1024×1024（不是「自定义…」起步值 350×350）
    expect(fit('1K', 'm-free-norules')).toBe('1024x1024');
    // 7) 脏值 → 有预设：归位首个预设
    expect(fit('abc', 'm-tier')).toBe('1K');
    // 8) 脏值 → sizes 空：保持原值、不抛错
    const dirtyOnFree = () => fit('abc', 'm-free-norules');
    expect(dirtyOnFree).not.toThrow();
    expect(dirtyOnFree()).toBe('abc');
  });

  it('queueRetry 移除旧条目并用同参数重新排队', async () => {
    const failed = mkEntry({
      id: 'q9', status: 'failed', error: 'boom',
      attempts: 2, // 旧条目重试过：重新排队必须把尝试次数清零
    });
    await queueRetry(failed);
    expect(api.removeFromQueue).toHaveBeenCalledWith(['q9']);
    const sent = vi.mocked(api.addToQueue).mock.calls.at(-1)?.[0];
    expect(sent).toHaveLength(1);
    expect(sent?.[0].id).toBe('');
    expect(sent?.[0].status).toBe('queued');
    expect(sent?.[0].error).toBe('');
    expect(sent?.[0].errorKind).toBeNull();
    expect(sent?.[0].attempts).toBe(0); // 归零：新任务不继承旧条目的尝试次数
    expect(sent?.[0].req).toEqual(failed.req);
  });

  it('shouldShowRetriedBadge：仅 attempts>1 显示徽标', () => {
    expect(shouldShowRetriedBadge(0)).toBe(false); // 入队未跑
    expect(shouldShowRetriedBadge(1)).toBe(false); // 首发即定稿
    expect(shouldShowRetriedBadge(2)).toBe(true); // 重试过
    expect(shouldShowRetriedBadge(3)).toBe(true);
    expect(shouldShowRetriedBadge(undefined)).toBe(false); // 旧快照无该字段
    expect(shouldShowRetriedBadge(null)).toBe(false);
  });

  it('stageOwnerId：优先 entryId，缺失回落 uid（重复入队时 uid 相同、id 不同）', () => {
    // 同一球员重复入队：两个条目 uid 都是 u1、id 分别为 e1/e2。
    // 若用 uid 命中，两个条目会同时显示阶段；用 entryId 才能唯一定位。
    expect(stageOwnerId({ entryId: 'e1', uid: 'u1' })).toBe('e1');
    expect(stageOwnerId({ entryId: 'e2', uid: 'u1' })).toBe('e2');
    // 旧事件不带 entryId：回落到 uid。
    expect(stageOwnerId({ uid: 'u1' })).toBe('u1');
    expect(stageOwnerId({ entryId: null, uid: 'u1' })).toBe('u1');
  });
});

describe('seed 官方取值范围（百炼 [0, 2147483647]）', () => {
  it('parseSeed：范围内取整，超上限与非法输入一律按随机', () => {
    expect(parseSeed('0')).toBe(0);
    expect(parseSeed(String(SEED_MAX))).toBe(SEED_MAX);
    expect(parseSeed('42.9')).toBe(42);
    expect(parseSeed(String(SEED_MAX + 1))).toBeNull();
    expect(parseSeed('')).toBeNull();
    expect(parseSeed('abc')).toBeNull();
    expect(parseSeed('-1')).toBeNull();
  });

  it('seedOutOfRange 只标记「看着合法但超上限」，供输入框标红', () => {
    imageaiStore.seed = '';
    expect(imageaiStore.seedOutOfRange).toBe(false);
    imageaiStore.seed = String(SEED_MAX);
    expect(imageaiStore.seedOutOfRange).toBe(false);
    imageaiStore.seed = String(SEED_MAX + 1);
    expect(imageaiStore.seedOutOfRange).toBe(true);
    // 非数字/负数走既有的「非法即随机」契约，用户一眼知道自己填错了，不额外标红。
    imageaiStore.seed = 'abc';
    expect(imageaiStore.seedOutOfRange).toBe(false);
    imageaiStore.seed = '';
  });
});

describe('promptOver（提示词超限派生，D3 跨组件单点）', () => {
  beforeEach(() => {
    imageaiStore.config = cfg;
    imageaiStore.providerId = 'provA';
    imageaiStore.model = 'm2';
  });

  it('未声明上限恒不超限；声明后超出才超限，恰好等于上限不超限', () => {
    imageaiStore.prompt = 'x'.repeat(50); // m2 未声明 maxPromptChars
    expect(imageaiStore.promptOver).toBe(false);

    imageaiStore.config = {
      ...cfg,
      providers: [
        {
          ...cfg.providers[0],
          models: [
            {
              model: 'mlimit',
              capabilities: {
                ...cfg.providers[0].models[0].capabilities,
                maxPromptChars: 10,
              },
            },
          ],
        },
      ],
    };
    imageaiStore.model = 'mlimit';
    imageaiStore.prompt = 'x'.repeat(11);
    expect(imageaiStore.promptOver).toBe(true);
    imageaiStore.prompt = 'x'.repeat(10);
    expect(imageaiStore.promptOver).toBe(false);
  });
});

describe('画廊记录（A1：持久化 + 双闸门前端接线）', () => {
  beforeEach(() => {
    imageaiStore.config = cfg;
    selectProvider('provA'); // model=m2, size=768x768, n=1, quality=auto, seed=''
    imageaiStore.templateId = 'tpl1';
    imageaiStore.prompt = '一张{{gender|男性}}脸';
    imageaiStore.results = [];
    imageaiStore.records = [];
    clearSourcePlayer();
    vi.mocked(api.generateImage).mockClear();
    vi.mocked(api.renderPrompt).mockClear();
    vi.mocked(api.getGallery).mockClear();
  });

  it('身份与模板 id 随请求发出：单张取数据源球员，队列逐行取球员名，模板 id 取当前值', async () => {
    // 单张：uid/name 来自数据源球员，templateId 来自当前选中模板
    setSourcePlayer('u1', '甲');
    vi.mocked(api.previewPrompt).mockResolvedValueOnce({ text: '甲的提示词', missing: [], defaulted: [] });
    vi.mocked(api.generateImage).mockResolvedValueOnce({ images: [] });
    await generate();
    expect(vi.mocked(api.generateImage).mock.calls[0][0]).toMatchObject({
      uid: 'u1', name: '甲', templateId: 'tpl1',
    });

    // 队列：逐行带各自球员名；换模板后取的是当前值（非写死）
    imageaiStore.templateId = 'tpl-m2';
    const entries = await buildQueueEntries([
      { uid: 'u1', name: '甲' },
      { uid: 'u2', name: '乙' },
    ]);
    expect(entries.map((e) => [e.req.uid, e.req.name, e.req.templateId])).toEqual([
      ['u1', '甲', 'tpl-m2'],
      ['u2', '乙', 'tpl-m2'],
    ]);
  });

  it('gallery 合并本会话 results 与载入 records，并按图 id 去重（results 优先）', () => {
    imageaiStore.results = [{ id: 'x', path: '/p/x.png', url: 'blob:x' }];
    imageaiStore.records = [
      { id: 'x', path: '/p/x.png', url: 'blob:x-old', imageAvailable: true, removable: false },
      { id: 'y', path: '', url: '', imageAvailable: false, removable: false },
    ];
    const g = imageaiStore.gallery;
    expect(g.map((i) => i.id)).toEqual(['x', 'y']);
    expect(g[0].url).toBe('blob:x'); // 去重保留本会话结果
    expect(g[1].imageAvailable).toBe(false);
  });

  it('loadImageState 载入有字节的持久记录并入画廊；图已不在的记录不进画廊', async () => {
    imageaiStore.config = null; // 触发真实拉取
    imageaiStore.records = [];
    imageaiStore.results = [];
    vi.mocked(api.getImageAiState).mockResolvedValueOnce(cfg);
    vi.mocked(api.getGallery).mockResolvedValueOnce([
      {
        id: 'g1', ts: '2026-09-26 10:00:00', uid: 'u1', name: '甲',
        model: 'm', prompt: 'p', negativePrompt: '', templateId: '',
        imageAvailable: true, path: '/tmp/g1.png',
      },
      {
        id: 'g2', ts: '2026-09-26 09:00:00', uid: 'u2', name: '乙',
        model: 'm', prompt: 'p', negativePrompt: '', templateId: '',
        imageAvailable: false, path: null,
      },
    ]);
    await loadImageState();
    // 只剩字节还在的那条：图已被会话清理的记录渲染出来只是空框，不入画廊。
    expect(imageaiStore.records.map((r) => r.id)).toEqual(['g1']);
    expect(imageaiStore.records[0]).toMatchObject({
      imageAvailable: true, removable: false, uid: 'u1', name: '甲',
    });
    expect(imageaiStore.gallery.map((i) => i.id)).toEqual(['g1']);
  });
});

describe('生成错误分类（A2：格式化与重试判定）', () => {
  it('formatError：Error 取 message，字符串原样，其余强转', () => {
    expect(formatError(new Error('boom'))).toBe('boom');
    expect(formatError('已取消')).toBe('已取消');
    expect(formatError(42)).toBe('42');
  });

  it('formatError：结构化错误取 message 并追加 userAction 建议', () => {
    const withAction = {
      kind: 'auth',
      message: '鉴权失败',
      retryable: false,
      userAction: '检查 API Key 是否正确或已过期',
    };
    expect(formatError(withAction)).toBe('鉴权失败\n建议：检查 API Key 是否正确或已过期');
    // 无建议类别（cancelled/internal 的 userAction 为 null）只给 message
    const noAction = {
      kind: 'internal',
      message: '队列正在执行中',
      retryable: false,
      userAction: null,
    };
    expect(formatError(noAction)).toBe('队列正在执行中');
  });

  it('isRetryableErrorKind：可重试类别与缺失类别为真，其余为假', () => {
    for (const k of ['network', 'rate_limited', 'provider', 'internal'] as const) {
      expect(isRetryableErrorKind(k)).toBe(true);
    }
    expect(isRetryableErrorKind(undefined)).toBe(true);
    expect(isRetryableErrorKind(null)).toBe(true);
    for (const k of [
      'auth',
      'invalid_param',
      'not_configured',
      'content_rejected',
      'cancelled',
      'io',
    ] as const) {
      expect(isRetryableErrorKind(k)).toBe(false);
    }
  });
});

describe('调用方式 callMode（A4：前端门控）', () => {
  // 同一服务商两个模型：m2 支持异步、m-sync 不支持，用于验证「能力位 + 用户选择」双门控。
  const asyncCfg: ImageConfig = {
    ...cfg,
    providers: [
      {
        ...cfg.providers[0],
        models: [
          {
            model: 'm2',
            capabilities: { ...cfg.providers[0].models[0].capabilities, supportsAsync: true },
          },
          {
            model: 'm-sync',
            capabilities: { ...cfg.providers[0].models[0].capabilities },
          },
        ],
      },
    ],
  };

  beforeEach(() => {
    imageaiStore.config = asyncCfg;
    imageaiStore.prompt = '脸';
    vi.mocked(api.generateImage).mockClear();
    vi.mocked(api.renderPrompt).mockClear();
    clearSourcePlayer();
  });

  it('selectProvider / selectModel 都把 callMode 归位 sync', () => {
    imageaiStore.callMode = 'async';
    selectProvider('provA');
    expect(imageaiStore.callMode).toBe('sync');

    imageaiStore.callMode = 'async';
    selectModel('m-sync');
    expect(imageaiStore.callMode).toBe('sync');
  });

  it('generate：支持异步的模型 + callMode=async 才把 async 送进请求', async () => {
    selectProvider('provA');
    selectModel('m2'); // supportsAsync=true
    imageaiStore.callMode = 'async';
    await generate();
    expect(vi.mocked(api.generateImage).mock.calls[0][0].callMode).toBe('async');
  });

  it('generate：模型不支持异步时即使 callMode=async 也送 null', async () => {
    selectProvider('provA');
    selectModel('m-sync'); // supportsAsync 缺省 false
    imageaiStore.callMode = 'async'; // 强行置位，模拟脏状态
    await generate();
    expect(vi.mocked(api.generateImage).mock.calls[0][0].callMode).toBeNull();
  });

  it('buildQueueEntries：同样按能力位门控 callMode', async () => {
    selectProvider('provA');
    selectModel('m2');
    imageaiStore.callMode = 'async';
    const entries = await buildQueueEntries([{ uid: 'u1', name: '甲' }]);
    expect(entries[0].req.callMode).toBe('async');

    selectModel('m-sync'); // 换不支持异步的模型
    imageaiStore.callMode = 'async'; // 再次强行置位
    const sync = await buildQueueEntries([{ uid: 'u2', name: '乙' }]);
    expect(sync[0].req.callMode).toBeNull();
  });
});

describe('输出格式 outputFormat（火山 Seedream / 硅基流动：能力位门控 + 请求带值）', () => {
  // 同一服务商两个模型：m2 可设 output_format、m-noformat 不可设，验证「勾了才能选、选了才发」。
  const fmtCfg: ImageConfig = {
    ...cfg,
    providers: [
      {
        ...cfg.providers[0],
        models: [
          {
            model: 'm2',
            capabilities: { ...cfg.providers[0].models[0].capabilities, supportsOutputFormat: true },
          },
          { model: 'm-noformat', capabilities: { ...cfg.providers[0].models[0].capabilities } },
        ],
      },
    ],
  };

  beforeEach(() => {
    imageaiStore.config = fmtCfg;
    imageaiStore.prompt = '脸';
    clearSourcePlayer();
    vi.mocked(api.generateImage).mockClear();
    vi.mocked(api.renderPrompt).mockClear();
  });

  it('selectProvider / selectModel 都把选择归位默认 png', () => {
    selectProvider('provA');
    selectModel('m2');
    imageaiStore.outputFormat = 'jpeg'; // 用户选择
    selectModel('m-noformat');
    expect(imageaiStore.outputFormat).toBe('png');
  });

  it('能力位门控：声明可设的模型带当前选择（单张与队列），未声明的送 null', async () => {
    selectProvider('provA');
    selectModel('m2'); // supportsOutputFormat=true
    imageaiStore.outputFormat = 'jpeg';
    await generate();
    expect(vi.mocked(api.generateImage).mock.calls[0][0].outputFormat).toBe('jpeg');
    const queued = await buildQueueEntries([{ uid: 'u1', name: '甲' }]);
    expect(queued[0].req.outputFormat).toBe('jpeg');

    selectModel('m-noformat'); // 不支持该参数
    await generate();
    expect(vi.mocked(api.generateImage).mock.calls[1][0].outputFormat).toBeNull();
    const none = await buildQueueEntries([{ uid: 'u2', name: '乙' }]);
    expect(none[0].req.outputFormat).toBeNull();
  });
});

describe('本次结果画廊：队列跑一张进一张、只收有字节的记录、保存用图自己的球员', () => {
  /** 队列增量采集是 fire-and-forget（setQueue 同步返回），测试里只能等它落地：
   *  readImage → createObjectURL → 前置插入，几轮宏任务足够。 */
  async function flush() {
    for (let i = 0; i < 3; i += 1) await new Promise((r) => setTimeout(r, 0));
  }

  const done = (id: string, uid: string, name: string, images: GenImage[]): QueueEntry =>
    mkEntry({ id, uid, name, status: 'success', images }, { n: images.length, seed: 42, uid, name });

  beforeEach(() => {
    imageaiStore.config = cfg;
    selectProvider('provA');
    imageaiStore.results = [];
    imageaiStore.records = [];
    clearSourcePlayer();
    vi.mocked(api.readImage).mockClear();
    vi.mocked(api.getGallery).mockClear();
    vi.mocked(api.saveAndReplace).mockClear();
    vi.mocked(api.previewSaveTarget).mockClear();
  });

  it('快照反复整份喂入也不重复采集；图带上条目的球员身份；无图记录不进画廊；保存用图自己的 uid', async () => {
    const batch = [
      done('zq1', 'zu1', '甲', [
        { id: 'zimg1', path: '/tmp/zimg1.png', bytes: 8 },
        { id: 'zimg2', path: '/tmp/zimg2.png', bytes: 8 },
      ]),
    ];

    // ① 队列完成一条 → 图立刻进本会话画廊（不必等整批收尾才补拉记录）
    setQueue(batch);
    await flush();
    expect(imageaiStore.results.map((r) => r.id).sort()).toEqual(['zimg1', 'zimg2']);
    // ② 身份来自条目本身：画廊卡据此保存回「这张图自己的球员」
    expect(imageaiStore.results[0]).toMatchObject({
      uid: 'zu1', name: '甲', size: '768x768', seed: '42',
    });

    // ③ 幂等：快照每完成一条就被整份替换一次，同一批成功条目会被反复喂进来
    setQueue(batch);
    await flush();
    setQueue([...batch]);
    await flush();
    expect(imageaiStore.results).toHaveLength(2);
    expect(new Set(imageaiStore.results.map((r) => r.id)).size).toBe(2);

    // ④ 保存对象取自图自带的 uid：工作台没选人也能存，且不因此改写 sourcePlayer
    expect(imageaiStore.sourcePlayer).toBeNull();
    await previewSaveTarget('zu1');
    expect(api.previewSaveTarget).toHaveBeenCalledWith('zu1', null);
    await saveAndReplace('zimg1', undefined, 'zu1', '甲');
    expect(api.saveAndReplace).toHaveBeenCalledWith('zimg1', 'zu1', true, undefined, undefined, undefined);
    expect(imageaiStore.sourcePlayer).toBeNull();
  });
});

describe('unknownPlaceholders：未知占位符只提示、不阻断', () => {
  it('已注册变量（含带默认值/空白写法）不报未知', () => {
    expect(unknownPlaceholders('{{age|25}}岁的{{ skinCode | 健康 }}肤色')).toEqual([]);
    expect(unknownPlaceholders('无占位符正文')).toEqual([]);
  });

  it('拼错的键即使带默认值也列出（去重、按首次出现顺序）', () => {
    expect(unknownPlaceholders('{{skinCod|健康}}、{{skinCod|古铜}}、{{nmae|球员}}')).toEqual([
      'skinCod',
      'nmae',
    ]);
  });

  it('解析口径与后端一致：首个 | 前为键；未闭合括号/空键不算', () => {
    // 默认值里再出现 | 不影响取键
    expect(unknownPlaceholders('{{hairColor|黑色|深色}}')).toEqual([]);
    // 半成品括号按普通文本，不误报
    expect(unknownPlaceholders('只有 {{foo 没有闭合')).toEqual([]);
    expect(unknownPlaceholders('{{|默认}}')).toEqual([]);
  });
});

/** 工程改造 P0 回归：模板竞态、画廊乱序、队列重入、重试回滚、画廊重试。
 *  对应 docs/前端分册/01 §12.6/12.10/12.14/12.16/12.23。 */
describe('工程改造 P0：异步守卫与失败补偿', () => {
  /** 可手动兑现的 promise：用来制造「先发后到」。 */
  function deferred<T>() {
    let resolve!: (v: T) => void;
    const promise = new Promise<T>((r) => (resolve = r));
    return { promise, resolve };
  }

  beforeEach(() => {
    vi.mocked(api.renderPrompt).mockClear();
    vi.mocked(api.previewPrompt).mockClear();
    vi.mocked(api.getGallery).mockClear();
    vi.mocked(api.startQueue).mockClear();
    vi.mocked(api.addToQueue).mockClear();
    vi.mocked(api.removeFromQueue).mockClear();
    clearSourcePlayer();
    imageaiStore.records = [];
    imageaiStore.results = [];
  });

  it('§12.6 applyTemplate 连切模板：先发的渲染结果不覆盖后选的模板正文', async () => {
    const slow = deferred<{ text: string; missing: string[]; defaulted: string[] }>();
    const fast = deferred<{ text: string; missing: string[]; defaulted: string[] }>();
    imageaiStore.config = {
      ...cfg,
      templates: [
        { id: 'tA', name: 'A', body: '模板A', negative: 'negA' },
        { id: 'tB', name: 'B', body: '模板B', negative: 'negB' },
      ],
    };
    vi.mocked(api.renderPrompt)
      .mockImplementationOnce(() => slow.promise)
      .mockImplementationOnce(() => fast.promise);

    const pA = applyTemplate('tA');
    const pB = applyTemplate('tB');
    fast.resolve({ text: '组装后B', missing: [], defaulted: [] });
    await pB;
    expect(imageaiStore.prompt).toBe('组装后B');

    slow.resolve({ text: '组装后A', missing: [], defaulted: [] });
    await pA;
    expect(imageaiStore.prompt).toBe('组装后B'); // 迟到的 A 不得串文
    expect(imageaiStore.templateId).toBe('tB');
  });

  it('§12.14 loadGalleryRecords 乱序：较早完成的一轮不覆盖较新结果', async () => {
    const older = deferred<GalleryItem[]>();
    const newer = deferred<GalleryItem[]>();
    vi.mocked(api.getGallery)
      .mockImplementationOnce(() => older.promise)
      .mockImplementationOnce(() => newer.promise);

    const p1 = loadGalleryRecords();
    const p2 = loadGalleryRecords();

    newer.resolve([
      { id: 'new', ts: 't', uid: null, name: null, model: 'm', prompt: 'p', negativePrompt: '',
        templateId: '', path: '/tmp/new.png', imageAvailable: true },
    ]);
    await p2;
    expect(imageaiStore.records.map((r) => r.id)).toEqual(['new']);

    older.resolve([
      { id: 'old', ts: 't', uid: null, name: null, model: 'm', prompt: 'p', negativePrompt: '',
        templateId: '', path: '/tmp/old.png', imageAvailable: true },
    ]);
    await p1;
    expect(imageaiStore.records.map((r) => r.id)).toEqual(['new']); // 旧一轮被丢弃
  });

  it('§12.10 queueStart 在途重入被拒绝，且不误清新批次的 batchId', async () => {
    const pending = deferred<void>();
    vi.mocked(api.startQueue).mockImplementationOnce(() => pending.promise);
    imageaiStore.queueRunning = false;

    const first = queueStart();
    const batchId = imageaiStore.queueBatchId;
    await expect(queueStart()).rejects.toThrow();
    expect(imageaiStore.queueBatchId).toBe(batchId); // 第二次被拒，不影响在途批次

    pending.resolve();
    await first;
    expect(imageaiStore.queueRunning).toBe(true);
  });

  it('§12.10 启动失败：批次 id 与「写盘中/收尾摘要」全部还原，护栏不被凭空打开', async () => {
    imageaiStore.queueBatchId = 'b1';
    imageaiStore.queueAutoReplacing = true; // 上一批正在写盘
    imageaiStore.queueFinished = { finished: 3, failed: 0, total: 3, batchId: 'b1' };
    imageaiStore.queueAutoReplace = { total: 3, applied: 3, missed: 0, failed: 0 };
    vi.mocked(api.startQueue).mockRejectedValueOnce(new Error('后端拒绝：队列已在运行'));

    await expect(queueStart()).rejects.toThrow('后端拒绝');

    // 恢复而非置空：置空会让仍在跑的 b1 的 autoreplace 事件全部 id 不匹配而被丢弃
    expect(imageaiStore.queueBatchId).toBe('b1');
    expect(imageaiStore.queueAutoReplacing).toBe(true); // writeBusy() 仍为真，写盘护栏不失效
    expect(imageaiStore.queueFinished).toEqual({ finished: 3, failed: 0, total: 3, batchId: 'b1' });
    expect(imageaiStore.queueAutoReplace).toEqual({ total: 3, applied: 3, missed: 0, failed: 0 });
  });

  it('§12.16 queueRetry 入队失败：本地镜像恢复，不让条目凭空消失', async () => {
    const entry = mkEntry({ status: 'failed', error: '超时', errorKind: 'network', attempts: 2 });
    setQueue([entry]);
    vi.mocked(api.removeFromQueue).mockResolvedValueOnce([]);
    vi.mocked(api.addToQueue).mockRejectedValueOnce(new Error('后端拒绝'));
    // 对齐查询挂起：先断言「失败瞬间界面被恢复」，再让它落地（服务端真相是旧条目确实已删）
    const resync = deferred<QueueEntry[]>();
    vi.mocked(api.queryQueue).mockImplementationOnce(() => resync.promise);

    await expect(queueRetry(entry)).rejects.toThrow('后端拒绝');
    expect(imageaiStore.queue.map((e) => e.id)).toEqual(['q1']); // 失败瞬间恢复为调用前的镜像

    resync.resolve([]);
    await Promise.resolve();
    await Promise.resolve();
    expect(imageaiStore.queue).toEqual([]); // 对齐后以服务端为准
  });

  it('§12.23 画廊首次载入失败后，下次进入仍会重试', async () => {
    imageaiStore.config = null;
    vi.mocked(api.getImageAiState).mockResolvedValueOnce(cfg);
    vi.mocked(api.getGallery).mockRejectedValueOnce(new Error('读盘失败')).mockResolvedValueOnce([
      { id: 'g9', ts: 't', uid: null, name: null, model: 'm', prompt: 'p', negativePrompt: '',
        templateId: '', path: '/tmp/g9.png', imageAvailable: true },
    ]);

    await loadImageState(); // 首次：画廊失败被吞掉，config 仍可用
    expect(imageaiStore.records).toEqual([]);

    await ensureGalleryLoaded(); // 再次进入：补拉成功
    expect(imageaiStore.records.map((r) => r.id)).toEqual(['g9']);
  });

  it('§12.11 上一批迟到的 finished：batchId 不匹配整体丢弃，匹配才收尾', async () => {
    await initQueueListeners(() => {});
    imageaiStore.queueBatchId = 'b-new';
    imageaiStore.queueRunning = true;
    imageaiStore.queueFinished = null;

    eventHandlers.get('gen:queue:finished')!({
      payload: { finished: 1, failed: 0, total: 1, batchId: 'b-old' },
    });
    expect(imageaiStore.queueFinished).toBeNull(); // 旧批收尾没挂到新批界面
    expect(imageaiStore.queueRunning).toBe(true); // 新批运行态未被旧批清掉

    eventHandlers.get('gen:queue:finished')!({
      payload: { finished: 2, failed: 0, total: 2, batchId: 'b-new' },
    });
    const fin = imageaiStore.queueFinished as QueueFinished | null; // 断言打破「= null」后的控制流窄化
    expect(fin?.total).toBe(2);
    expect(imageaiStore.queueRunning).toBe(false);
  });
});
