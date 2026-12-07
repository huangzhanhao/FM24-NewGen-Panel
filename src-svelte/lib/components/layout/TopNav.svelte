<!-- TopNav · 顶栏三工作台导航：存档资料 → 头像替换 → AI 生图
     三样视觉语义：序号圆（顶栏是 1→2→3 的有序流程，不是平级标签页）、
     chip 间连接线（有序语义）、状态点（该台就绪度）

     【关键分离】当前台 = 用户选择（chip 高亮，可自由跳转）；该做哪一步 = 派生
     （连接线点亮 + 状态点变色）。两者各表达一件事，不打架：即使停在 ③AI 生成头像，
     若 ① 还没备齐，①② 之间的连接线不会点亮、① 的状态点仍是琥珀 -->
<script module lang="ts">
  // 工作台四态：顶栏状态圆点的判据（原为独立 stores/status.svelte.ts，现按职能并回本组件）。
  // 为什么放组件而不放 store 层：它只服务这一处，且两个 store 都放不下——ui 处于
  // app → text.ts → ui 这条链的末端，反向 import 会把链闭合成环（imageai 顶层的 onScopeReset
  // 会在 app 初始化未完时撞 TDZ）；app 反过来 import imageai 是同一个环的另一头。
  // 写成模块脚本而不是实例脚本：判据是纯函数，放在模块级才能被 TopNav.status.test.ts 直接 import。
  // 注意：这里 import 的 store 供实例脚本共用，实例脚本不得重复声明同名 import。
  import { appStore } from '../../stores/app.svelte';
  import { imageaiStore, writeBusy } from '../../stores/imageai.svelte';
  import type { Workbench } from '../../stores/ui.svelte';

  /** 工作台四态（不新增中间态，也不允许组件自造名字）：
   *  normal=前置齐备可开工；running=有任务在跑；blocked=缺前置条件；failed=上次操作失败待处理。 */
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
</script>

<script lang="ts">
  import { tip } from '../../stores/app.svelte';
  import { ui } from '../../stores/ui.svelte';
  import { t } from '../../text';

  /** 三台定义：顺序即主流程顺序（备料 → 替换 → 可选 AI 生图）。
   *  只存 id，label 在模板里现取 t.workbench[id]——存字符串会快照住初始语言，切换后不刷新 */
  const items: ReadonlyArray<{ id: Workbench }> = [
    { id: 'archive' },
    { id: 'replace' },
    { id: 'ai' },
  ];

  /** 四态判据见文件顶部的模块脚本（要同时读两个 store，放进组件实例脚本就没法单测）。
   *  running = 该台有任务在跑；failed = 上次操作失败；blocked = 缺前置条件；normal = 可开工。 */
  const states = $derived(items.map((it) => workbenchStatus(it.id)));

  /** 四态 → 圆点类名：沿用既有 .wb-dot 的几何，只补两种颜色，不重做视觉。 */
  const DOT: Record<WorkbenchStatus, string> = {
    normal: 'ok',
    running: 'running',
    blocked: 'warn',
    failed: 'danger',
  };

  /** ③chip 的队列角标：待跑 + 在跑条数。队列坞只在 AI 台渲染，切走后仍靠它感知队列在跑/攒了多少；
   *  不放状态栏——那里横向没有余量，且已被两条进度通道占着 */
  const queueBadge = $derived(
    imageaiStore.queue.filter(
      (e) => e.status === "queued" || e.status === "running",
    ).length,
  );

  /** 连接线点亮条件：它**前面所有的台**都就绪 */
  function lineDone(i: number): boolean {
    return states.slice(0, i).every((s) => s === 'normal');
  }

  /** 悬停说明必须带文字（颜色本身不是信息）：四态各有自己的一句话。
   *  【为什么是 $derived】t.* 是 getter，写成普通常量会在实例初始化时冻结语言快照，
   *  切换语言后 tooltip 仍停在旧语言（与 items 里「现取 t.workbench[id]」同一条纪律）。 */
  const stateTitle: Record<WorkbenchStatus, string> = $derived({
    normal: t.workbench.stateOk,
    running: t.workbench.stateRunning,
    blocked: t.workbench.stateWarn,
    failed: t.workbench.stateFailed,
  });

  /** 顶栏右端作用域回显：始终显示**激活档**（真实作用域），不随侧栏下拉的浏览态变化——
   *  队列绑定的是作用域，「现在到底在哪个档组」必须一眼可见 */
  const basename = (p: string) => p.split(/[\\/]/).filter(Boolean).pop() ?? p;
  const scopeText = $derived.by(() => {
    const s = appStore.snapshot;
    if (!s) return '';
    const g = s.currentGroup ? basename(s.currentGroup) : t.workbench.scopeNoGroup;
    return `${s.currentProfile}${t.workbench.scopeSep}${g}`;
  });
</script>

<div class="topnav-card">
  <ol class="topnav" aria-label={t.workbench.navAria}>
    {#each items as it, i (it.id)}
      <!-- chip 之间的连接线（第一枚前面没有）：它之前的台全部就绪时整条点亮 -->
      {#if i > 0}
        <li class="wb-line" class:done={lineDone(i)} aria-hidden="true"></li>
      {/if}
      <li>
        <!-- 状态点只表达就绪度，**绝不因此禁用 chip**：点进去才知道差哪一项，禁用等于把用户锁在外面 -->
        <button
          class="pill-btn wb"
          class:current={ui.workbench === it.id}
          aria-current={ui.workbench === it.id ? 'page' : undefined}
          onclick={() => (ui.workbench = it.id)}
        >
          <span class="num">{i + 1}</span>
          <span>{t.workbench[it.id]}</span>
          <span class="wb-dot {DOT[states[i]]}" use:tip={stateTitle[states[i]]}></span>
          {#if i === 2 && queueBadge > 0}
            <span class="wb-badge" use:tip={t.gen.queue.tabQueue}
              >{queueBadge}</span
            >
          {/if}
        </button>
      </li>
    {/each}
  </ol>
  {#if scopeText}
    <span class="wb-scope">{scopeText}</span>
  {/if}
</div>
