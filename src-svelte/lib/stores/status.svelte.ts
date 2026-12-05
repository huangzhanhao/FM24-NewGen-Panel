/**
 * 工作台状态派生（唯一入口）：把「就绪 / 进行中 / 受阻 / 失败」四态收成一份判据。
 *
 * 为什么单列一个模块：判据同时要读 appStore（档/组/缓存/写盘）与 imageaiStore（模型/Key/队列），
 * 而 imageai 已经反向依赖 app；放在 app.svelte.ts 会成环，放在组件里则三处各写一份、口径漂移。
 *
 * 四态语义（不新增中间态，也不允许组件自造名字）：
 *  - normal  正常：该台的前置条件齐备，可以直接开工
 *  - running 进行中：该台有任务在跑（写盘、扫描、队列、单张生成）
 *  - blocked 受阻：缺前置条件（未激活/未选组/缓存空/未配模型或 Key）
 *  - failed  失败：上一次操作以失败收尾，需要用户看一眼原因再重试
 */
import { appStore } from './app.svelte';
import { imageaiStore, writeBusy } from './imageai.svelte';
import type { Workbench } from './ui.svelte';

export type WorkbenchStatus = 'normal' | 'running' | 'blocked' | 'failed';

/** AI 台就绪判据：模型已选 + Key 已设（本地 ComfyUI 免 Key）+ 名单缓存非空。 */
export function aiReady(): boolean {
  const modelSet = !!imageaiStore.model;
  const keySet =
    imageaiStore.provider?.kind === 'localcomfyui' || !!imageaiStore.keysSet[imageaiStore.providerId];
  return modelSet && keySet && appStore.rosterCacheReady;
}

/** 单个工作台的四态。顺序即优先级：正在跑 > 刚失败 > 是否就绪。 */
export function workbenchStatus(id: Workbench): WorkbenchStatus {
  if (id === 'archive') {
    // 归档台的「进行中」= 写盘或名单扫描/完整性检查（轻量任务通道）
    if (writeBusy() || appStore.taskRunning) return 'running';
    return appStore.archiveReady ? 'normal' : 'blocked';
  }
  if (id === 'replace') {
    if (writeBusy()) return 'running';
    // 替换失败后停在 failed，直到下一次成功替换把它翻回 normal
    if (appStore.lastResult === 'failed') return 'failed';
    return appStore.replaceReady ? 'normal' : 'blocked';
  }
  if (imageaiStore.generating || imageaiStore.queueRunning || imageaiStore.queueAutoReplacing) {
    return 'running';
  }
  // 本批有失败条目：仍需用户处理（重试或移除），按失败呈现而不是「就绪」
  if ((imageaiStore.queueFinished?.failed ?? 0) > 0) return 'failed';
  return aiReady() ? 'normal' : 'blocked';
}
