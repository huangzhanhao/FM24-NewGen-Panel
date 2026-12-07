<!-- AvatarPopover · 头像预览气泡：悬停/聚焦触发按钮即在按钮上方弹 186×186 气泡（带「加载中…」）。
     移到气泡上不关、移出延迟 160ms 关；点击 → 钉住。
     钉住态靠右上角 ×、点气泡外任意处 / Esc / 再点同一按钮关闭。
     解析结果按 key 缓存（反复悬停不重复读盘）；groupKey 变化（切组）或组件卸载时整体失效并释放 blob。
     两处取图途径不同（名单预览问后端要路径、快照预览行内自带路径），所以 resolve 由父组件注入；
     状态机/缓存/定位/样式在本组件单点维护，只由 AvatarThumb 挂载并驱动 -->
<script module lang="ts">
  /** 单个头像的解析结果：url=null 表示取不到（err 为给用户看的原因，如「未找到头像图片」） */
  export interface AvatarEntry {
    url: string | null;
    err: string;
  }
  /** 气泡实例方法集：父组件经 bind:this 获取，接到行内触发按钮的鼠标/键盘事件上 */
  export interface AvatarPopoverApi {
    open: (key: string, el: HTMLElement, pin: boolean) => Promise<void>;
    scheduleClose: () => void;
    close: () => void;
  }
</script>

<script lang="ts">
  import { t } from "../../text"; // 全局文案常量
  import { tip } from "../../stores/app.svelte";
  import Icon from "../../ui/Icon.svelte";

  let {
    resolve,
    groupKey,
  }: {
    resolve: (key: string) => Promise<AvatarEntry>;
    groupKey: unknown; // 缓存失效键：变化（切组）即释放全部 blob 并关气泡
  } = $props();

  // 气泡状态：null=关闭；pin=true=点击钉住，鼠标移出不关闭
  let pop = $state<{
    key: string;
    url: string | null;
    err: string;
    loading: boolean;
    x: number;
    y: number;
    pin: boolean;
  } | null>(null);
  // 头像标识 → 解析结果缓存（同一次浏览反复悬停不重复走 IPC/读图）
  const cache = new Map<string, AvatarEntry>();
  // 缓存代次：切组/销毁即 +1。在途 resolve 回来时代次已变就自行回收 blob 且不写缓存——
  // popToken 只管「当前气泡」的回填，管不了这份比气泡活得久的缓存。
  let cacheEpoch = 0;
  let popToken = 0; // 每次打开自增，快速来回悬停时丢弃过期的异步回填
  let hoverTimer: ReturnType<typeof setTimeout> | undefined;
  // 气泡的锚（触发按钮）：只在定位重算时读，不需要响应式，因此用普通变量
  let anchorEl: HTMLElement | null = null;

  /** 释放缓存里的全部 blob 并清空（blob URL 不随组件消失而回收，切组与卸载都得做） */
  function releaseCache() {
    cacheEpoch++;
    for (const e of cache.values()) {
      if (e.url) URL.revokeObjectURL(e.url);
    }
    cache.clear();
  }

  // groupKey 变化（切组）后旧头像包的解析结果全部失效：释放 blob、清缓存、关气泡。
  // 这里直接置空 pop 而不经 close()——close 会读 pop，把「气泡开关」变成 effect 依赖，
  // 开气泡就会立刻被本 effect 关掉（读依赖 → 重跑 → 关闭的循环）。
  // 清理函数里再释放一次：组件被销毁（如 AvatarThumb 的 {#key path} 重建）时缓存里的 blob 也得回收
  $effect(() => {
    void groupKey;
    releaseCache();
    clearTimeout(hoverTimer);
    pop = null;
    return () => {
      clearTimeout(hoverTimer);
      releaseCache();
    };
  });

  /** 气泡固定定位：优先按钮上方居中，上方空间不足翻下方，横向夹到视口内 */
  function popPos(el: HTMLElement) {
    const W = 204,
      H = 232; // 气泡宽/高（图 186×186 + 内边距 + 图注）
    const r = el.getBoundingClientRect();
    const x = Math.min(
      Math.max(8, r.left + r.width / 2 - W / 2),
      Math.max(8, window.innerWidth - W - 8),
    );
    const y =
      r.top - H - 8 >= 8
        ? r.top - H - 8
        : Math.min(r.bottom + 8, Math.max(8, window.innerHeight - H - 8));
    return { x, y };
  }

  /** 取单头像解析结果：缓存命中直接回，未命中调注入的 resolve 并入缓存（气泡已移走也照样入缓存） */
  async function loadEntry(key: string): Promise<AvatarEntry> {
    const cached = cache.get(key);
    if (cached) return cached;
    const epoch = cacheEpoch;
    let entry: AvatarEntry;
    try {
      entry = await resolve(key);
    } catch (e) {
      entry = { url: null, err: String(e) }; // 如「请先选择头像包目录」
    }
    if (epoch !== cacheEpoch) {
      // 切组/销毁后的迟到结果：缓存已被清空，组件可能已不存在，没人再替它 revoke。
      // 这里就地回收并拒绝入缓存，避免切组后同 key 命中上一组的图。
      if (entry.url) URL.revokeObjectURL(entry.url);
      return entry;
    }
    cache.set(key, entry);
    return entry;
  }

  /** 打开气泡：pin=false 悬停（移出即关）、pin=true 点击钉住；点已打开的同一气泡则取消钉住/关闭 */
  export async function open(key: string, el: HTMLElement, pin: boolean) {
    clearTimeout(hoverTimer);
    anchorEl = el; // 定位锚：滚动/缩放期间靠它重算，气泡才跟得住头像
    if (pop?.key === key) {
      if (pin) {
        if (pop.pin) pop = null;
        else pop.pin = true;
      }
      return;
    }
    const token = ++popToken;
    const cached = cache.get(key);
    pop = {
      key,
      url: cached?.url ?? null,
      err: cached?.err ?? "",
      loading: !cached,
      x: popPos(el).x,
      y: popPos(el).y,
      pin,
    };
    if (cached) return;
    const entry = await loadEntry(key);
    // 异步回来时用户已移到别的按钮/关闭：不回填旧气泡（blob 已入缓存，下次直接命中）
    if (token !== popToken || pop?.key !== key) return;
    pop.url = entry.url;
    pop.err = entry.err;
    pop.loading = false;
  }

  /** 离开按钮/气泡：钉住态保留，未钉住延迟 160ms 关闭，给鼠标移进气泡留裕量 */
  export function scheduleClose() {
    if (pop?.pin) return;
    clearTimeout(hoverTimer);
    hoverTimer = setTimeout(() => {
      if (!pop?.pin) pop = null;
    }, 160);
  }

  /** 立即关闭气泡（点外部 / × / Esc） */
  export function close() {
    clearTimeout(hoverTimer);
    pop = null;
  }

  // 仅钉住态挂窗口 Esc 监听
  $effect(() => {
    if (!pop?.pin) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") close();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });

  // 气泡跟随锚点：位置在打开时算一次，之后表格滚动 / 窗口缩放都会让 fixed 坐标失效——
  // 气泡会飘在旧位置，与头像错位。打开期间监听任意滚动容器（capture 才能收到 .table-scroll
  // 这类内层滚动）与窗口 resize，用 rAF 合并同一帧内的多次事件，避免每滚一像素就量一次布局。
  // 锚点已被卸载（翻页/换筛选）或整行滚出视口则直接关闭：留一个指着空处的气泡比关掉更糟。
  $effect(() => {
    if (!pop) return; // 关闭态不挂监听
    const el = anchorEl;
    if (!el) return;
    let raf = 0;
    const follow = () => {
      raf = 0;
      if (!pop) return;
      const r = el.getBoundingClientRect();
      const outside =
        r.bottom < 0 || r.top > window.innerHeight || r.right < 0 || r.left > window.innerWidth;
      if (!el.isConnected || outside) {
        pop = null;
        return;
      }
      const next = popPos(el);
      pop.x = next.x;
      pop.y = next.y;
    };
    const onMove = () => {
      if (!raf) raf = requestAnimationFrame(follow);
    };
    window.addEventListener("scroll", onMove, { capture: true, passive: true });
    window.addEventListener("resize", onMove, { passive: true });
    return () => {
      if (raf) cancelAnimationFrame(raf);
      window.removeEventListener("scroll", onMove, { capture: true });
      window.removeEventListener("resize", onMove);
    };
  });
</script>

{#if pop}
  {#if pop.pin}
    <button
      type="button"
      class="pop-backdrop"
      aria-label={t.table.avatarClose}
      onclick={close}
    ></button>
  {/if}
  <div
    class="avatar-pop"
    class:pin={pop.pin}
    style:left="{pop.x}px"
    style:top="{pop.y}px"
    role="dialog"
    tabindex="-1"
    aria-label={t.table.avatarAria}
    onmouseenter={() => clearTimeout(hoverTimer)}
    onmouseleave={scheduleClose}
  >
    <div class="pop-body" aria-live="polite">
      {#if pop.loading}
        <span class="pop-status">{t.table.avatarLoading}</span>
      {:else if pop.url}
        <img src={pop.url} alt={pop.key} />
      {:else}
        <span class="pop-status err" use:tip={pop.err}>{pop.err}</span>
      {/if}
    </div>
    <div class="pop-cap mono" use:tip={pop.key}>{pop.key}</div>
    {#if pop.pin}
      <button type="button" class="icon-btn sm pop-x" aria-label={t.table.avatarClose} onclick={close}>
        <Icon name="x" stroke={2.2} />
      </button>
    {/if}
  </div>
{/if}

<style>
  /* 钉住态的透明捕获层：点气泡外任意处关闭（浮在所有内容之上、气泡之下） */
  .pop-backdrop { position: fixed; inset: 0; z-index: var(--z-popover); margin: 0; padding: 0; border: 0; background: transparent; cursor: default; }
  /* 头像气泡：固定定位脱离滚动容器；入场动画走全局动效令牌（180ms / 4px，符合动效约束）。
     keyframe 用组件专属名，避免与 app.css 的全局 pop-in 重名造成语义混淆 */
  .avatar-pop { position: fixed; z-index: var(--z-popover-top); width: 204px; padding: var(--sp-3); border: 1px solid var(--hairline-2); border-radius: var(--radius-md); background: var(--bg-surface); box-shadow: var(--shadow-2), var(--shadow-pop); animation: avatar-pop-in var(--dur-slow) var(--ease-out); }
  @keyframes avatar-pop-in {
    from { opacity: 0; transform: translateY(4px); }
    to { opacity: 1; transform: none; }
  }
  .pop-body { width: 186px; height: 186px; display: grid; place-items: center; background: var(--bg-inset); border-radius: calc(var(--radius-md) - 2px); overflow: hidden; }
  .pop-body img { display: block; width: 100%; height: 100%; object-fit: contain; }
  .pop-status { padding: var(--sp-3); font-size: var(--fs-sm); line-height: 1.6; color: var(--text-3); text-align: center; }
  .pop-status.err { color: var(--danger); }
  /* 气泡底部的头像标识原文：超长省略，悬停看全文 */
  .pop-cap { margin-top: var(--sp-2); font-size: var(--fs-xs); color: var(--text-3); text-align: center; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  /* 钉住态关闭钮：20×20 表面色小圆角钮，悬停转危险色，两主题均清晰 */
  /* 关闭钮：几何走全局 .icon-btn.sm（20px 方钮），本处只保留浮层定位与边框配色 */
  .pop-x { position: absolute; top: 4px; right: 4px; border: 1px solid var(--hairline-2); background: var(--bg-surface); color: var(--text-2); line-height: 1; }
  .pop-x :global(svg) { width: 11px; height: 11px; }
  .pop-x:hover { background: var(--danger-soft); border-color: var(--danger); color: var(--danger); }
</style>
