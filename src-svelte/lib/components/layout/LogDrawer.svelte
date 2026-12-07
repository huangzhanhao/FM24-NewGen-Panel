<!-- LogDrawer · 左侧滑出的日志抽屉：按级别过滤展示日志，可打开日志文件与清空显示；虚拟滚动只渲染可见行；右缘可拖宽 -->
<script module lang="ts">
  /** 抽屉宽度跨开合记忆：只在本次会话内有效（窗口尺寸本身不落盘，宽度跟着它走）。
   *  初值 720 是「加宽后」的默认档：旧值 560 只够看清 12px 等宽日志的中后段，
   *  而替换流水线一行常带档路径 + UID + 结果，560 必然横向截断 */
  let rememberedWidth = 720;
</script>

<script lang="ts">
  import { VList } from "virtua/svelte";
  import type { VListHandle } from "virtua/svelte";
  import { openPath, revealItemInDir } from "@tauri-apps/plugin-opener";
  import { appStore, reloadLogs } from "../../stores/app.svelte";
  import {
    clearDisplay,
    filterLines,
    LEVELS,
    logStore,
  } from "../../stores/log.svelte";
  import { ui } from "../../stores/ui.svelte";
  import { t } from "../../text";
  import Icon from "../../ui/Icon.svelte";
  import { showError } from "../../ui/dialog";
  import type { LogLine } from "../../types";

  // 抽屉打开期间，过滤条件变化才从 Rust 环形缓冲重查（前端缓冲只承接 log:batch 增量）
  // 【为何不把「打开抽屉」也当触发点】reloadLogs 是清空 + 全量回填：重开时重查会把用户刚点
  // 「清空显示」清掉的日志从后端原样灌回。故打开时只记条件基线；启动首次回填由 initListeners
  // 负责，重开期间的日志靠 log:batch 补齐
  let syncedKey: string | null = null; // 已重查过的过滤条件（非响应式）；null = 尚未建立基线

  $effect(() => {
    if (!ui.logOpen) {
      syncedKey = null; // 关抽屉即忘掉基线：下次打开只记条件、不重查
      return;
    }
    stick = true; // 打开与切换过滤都恢复贴底，默认看到最新日志
    // 每次打开都把记忆宽度夹回当前窗口：上次在大窗口拖到 1000，这次窗口只有 800 时不该越界。
    // clampWidth 幂等，拖动中重跑也只回到同一个值
    width = clampWidth(width);
    // 同步读取 level/only 建立依赖：任一项变化本 effect 即重跑
    const key = `${logStore.level}|${logStore.only}`;
    if (syncedKey === null) {
      syncedKey = key; // 刚打开：只记基线，不回填
      return;
    }
    if (key === syncedKey) return;
    syncedKey = key;
    void reloadLogs().catch(showError); // 回查失败要报出来，否则用户以为是「没有日志」
  });

  let vlist = $state<VListHandle>();

  /** 是否贴底跟随：用户向上滚离底部时暂停自动跟随，滚回底部后恢复 */
  let stick = true;

  /** 滚动时判断是否贴底：距底部 24px 内视为贴底 */
  function onScroll() {
    const vl = vlist;
    if (!vl) return;
    stick =
      vl.getScrollSize() - vl.getScrollOffset() - vl.getViewportSize() < 24;
  }

  /** 跳到最后一行（align:end 让行尾贴住视口底部）；视口未测得尺寸时等下一帧重试 */
  function jumpToBottom(count: number) {
    const vl = vlist;
    if (!vl) return; // 抽屉已关闭（组件销毁）则终止重试
    if (vl.getViewportSize() <= 0) {
      requestAnimationFrame(() => jumpToBottom(count));
      return;
    }
    vl.scrollToIndex(count - 1, { align: "end" });
  }

  // 显示用日志：按级别与“仅该级别”过滤后的结果
  const shown = $derived(
    filterLines(logStore.lines, logStore.level, logStore.only),
  );

  // 贴底跟随：数据变化（回填 / 新日志到达 / 过滤结果更新）时滚到最后一行。
  // 推迟到微任务，确保 VList 内部已按新数据完成布局
  $effect(() => {
    if (!ui.logOpen) return;
    const list = shown; // 取数组引用：回填或过滤变化都会生成新数组
    const n = list.length;
    if (!n || !stick) return;
    void vlist; // 依赖 VList 挂载完成
    queueMicrotask(() => jumpToBottom(n));
  });

  /** 用系统默认程序打开快照的 logPath；失败（如 .log 无关联程序）时降级为在资源管理器中定位 */
  async function openLogFile() {
    const p = appStore.snapshot?.logPath;
    if (!p) return;
    try {
      await openPath(p);
    } catch {
      await revealItemInDir(p);
    }
  }

  /** 打开应用数据目录：日志文件就在 data 目录里，在文件管理器中定位它即等于直达目录。
   *  数据目录路径随平台不同（Windows %APPDATA%、macOS Application Support、Linux XDG），
   *  后端启动时也会把路径写进日志第一条（「应用数据目录：…」）。 */
  async function openDataDir() {
    const p = appStore.snapshot?.logPath;
    if (!p) return;
    await revealItemInDir(p);
  }

  // ---- 右缘拖宽 ----------------------------------------------------------------------------------------------------
  /** 左缘固定在 0，所以「指针 x」即等于目标宽度，无需记录起始偏移 */
  /* 三档全部用 px，不用 vw / 百分比：
     - 下限是「一行日志不折行」的物理底线（级别 + 模块 + 正文约 420），它与窗口宽度无关；
       写成 92vw 时窄窗会把这条底线一起缩小，结果 800 宽的窗口只剩 736、600 宽只剩 552，
       一旦再开侧栏就压到读不了；
     - 上限也改成 px 减法（innerWidth − 200），比例只影响「留多少给主界面」，
       px 减法在任何窗口宽度下留出的主界面宽度都可预测。 */
  const W_MIN = 420;   // 再窄，「级别 + 模块 + 正文」会被压成多行，失去单行速读的意义
  const W_MAX = 1120;  // 上限：1280 窗口下仍留出右侧主界面，避免拖成第二块黑板
  const W_GUTTER = 200; // 抽屉展开时右侧至少留给主界面的像素数
  let width = $state(rememberedWidth);
  let resizing = $state(false);

  /** 上限同时受窗口约束：窄窗里拖到 1120 会盖住整个界面 */
  function clampWidth(px: number) {
    const winMax = Math.max(W_MIN, window.innerWidth - W_GUTTER);
    return Math.round(Math.min(Math.min(W_MAX, winMax), Math.max(W_MIN, px)));
  }

  /** 指针捕获写在手柄上：拖动时指针移出手柄（甚至移出窗口）也不丢事件 */
  function startResize(e: PointerEvent) {
    if (e.button !== 0) return; // 右键/中键不参与拖宽
    resizing = true;
    (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
    e.preventDefault(); // 抑制拖拽选取日志文本
  }
  function moveResize(e: PointerEvent) {
    if (!resizing) return;
    width = clampWidth(e.clientX);
    rememberedWidth = width;
  }
  function endResize(e: PointerEvent) {
    if (!resizing) return;
    resizing = false;
    const el = e.currentTarget as HTMLElement;
    if (el.hasPointerCapture(e.pointerId)) el.releasePointerCapture(e.pointerId);
  }
  /* 不提供键盘调宽：手柄已退出 Tab 序列（tabindex=-1），键盘用户无需为「拖宽」学一套新快捷键；
     窗口尺寸变化时由 clampWidth 兜住，宽度不会越界。 */
</script>

<!-- 窗口级 Esc 监听（svelte:window 不能放在 {#if} 内）；抽屉未开时短路。
     onresize 同权：窗口变窄时把已记住的宽度拉回可用范围，避免抽屉越出窗口 -->
<svelte:window
  onkeydown={(e) => e.key === "Escape" && ui.logOpen && (ui.logOpen = false)}
  onresize={() => (width = clampWidth(width))}
/>

{#if ui.logOpen}
  <!-- 半透明遮罩：点击关闭抽屉；键盘关闭由上面的窗口级 Esc 承担 -->
  <div
    class="drawer-backdrop"
    role="presentation"
    onclick={() => (ui.logOpen = false)}
  ></div>
  <aside class="drawer" class:resizing style="width:{width}px">
    <div class="drawer-tools">
      <strong>{t.log.title}</strong>
      <label class="switch">
        <input type="checkbox" bind:checked={logStore.only} />
        <span class="track"></span>
        {t.log.onlyLevel}
      </label>
      <!-- 级别值是过滤协议值（与后端 query_logs 同一口径），勿改 -->
      <select bind:value={logStore.level}>
        {#each LEVELS as l}<option value={l}>{l}</option>{/each}
      </select>
      <span class="flex-1"></span>
      <button class="btn" onclick={openLogFile}>{t.log.openFileBtn}</button>
      <button class="btn" onclick={openDataDir}>{t.log.openDirBtn}</button>
      <button class="btn" onclick={clearDisplay}>{t.log.clearBtn}</button>
      <button
        class="icon-btn"
        onclick={() => (ui.logOpen = false)}
        aria-label={t.log.closeAria}
      >
        <Icon name="x" />
      </button>
    </div>
    <div class="drawer-body">
      <!-- VList：data 传全量、只渲染可见行；onscroll 跟踪是否贴底，决定新日志到达时是否自动跟随 -->
      <VList
        bind:this={vlist}
        data={shown}
        onscroll={onScroll}
        style="height:100%"
      >
        <!-- 行模板：VList 按可见行逐行回调此 snippet -->
        {#snippet children(line: LogLine)}
          <!-- 行色按级别小写类名（.error 等）；字号/等宽/内边距见 app.css .drawer-body .log-line -->
          <div class="log-line {line.level.toLowerCase()}">
            | {line.ts} | {line.level} | {line.module} | {line.message}
          </div>
        {/snippet}
      </VList>
    </div>
    <!-- 右缘拖宽手柄：视觉上只有一条 2px 竖线（悬停/拖动时亮起），命中区 10px 便于抓取。
         仍用 <button> 承载：拖拽是「按钮上的指针动作」，原生按钮天然带可交互语义，检查器无需豁免。
         tabindex="-1" 是刻意的 —— 本手柄只服务指针，若留在 Tab 序列里就成了「能聚焦、按了没反应」的死停点
         （键盘用户改用窗口宽度/切工作台即可获得同样的可读性，不需要为拖宽再记一套快捷键）。 -->
    <button
      type="button"
      class="drawer-resizer"
      tabindex="-1"
      aria-label={t.log.resizeAria}
      onpointerdown={startResize}
      onpointermove={moveResize}
      onpointerup={endResize}
      onpointercancel={endResize}
    ></button>
  </aside>
{/if}
