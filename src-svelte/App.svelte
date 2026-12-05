<!-- 根组件：只做布局骨架与启动装配，不含业务规则。
     骨架 = 侧边栏 + 主区（按 ui.workbench 切换三个工作台）+ 状态栏 + 日志抽屉（浮层，置于主布局外）。
     装配 = 首帧前写 data-theme（防主题闪烁）、挂载时订阅后端事件（替换流水线经 notifyReplaceResult
     弹收尾提示，生图队列订阅与队列坞是否挂载无关）。前置条件提示等业务规则单点在 stores 里。 -->
<script lang="ts">
  import { onMount } from "svelte";
  import { getCurrentWindow } from "@tauri-apps/api/window";
  import { WebviewWindow } from "@tauri-apps/api/webviewWindow";
  import Sidebar from "./lib/components/layout/Sidebar.svelte";
  import TopNav from "./lib/components/layout/TopNav.svelte";
  import SetupCard from "./lib/components/setup/SetupCard.svelte";
  import ReplacePanel from "./lib/components/replace/ReplacePanel.svelte";
  import PlayerViewer from "./lib/components/replace/PlayerViewer.svelte";
  import RosterSnapshotTabs from "./lib/components/results/RosterSnapshotTabs.svelte";
  import ImageAiPanel from "./lib/components/imageai/ImageAiPanel.svelte";
  import StatusBar from "./lib/components/layout/StatusBar.svelte";
  import LogDrawer from "./lib/components/layout/LogDrawer.svelte";
  import { appStore, initListeners } from "./lib/stores/app.svelte";
  import { initQueueListeners } from "./lib/stores/imageai.svelte";
  import { notifyReplaceResult, showError } from "./lib/ui/dialog";
  import { applyTheme, ui } from "./lib/stores/ui.svelte";

  // 首帧前就得在 <html> 上写好 data-theme：晚一帧就会按默认主题闪一下。
  applyTheme();

  onMount(() => {
    // 初始化失败要显性告知：旧实现不接 promise，订阅中途失败会静默留下半个应用（无进度、无日志）
    void initListeners(notifyReplaceResult).catch(showError);
    // 队列事件订阅不挂在队列坞上：切走 AI 台期间 running/finished 仍照常入账，
    // 侧栏 queueRunning 护栏与回台后的快照/收尾摘要才不会因组件卸载而失真。
    void initQueueListeners(showError).catch(showError);
    // 主窗口关闭时顺手关掉独立帮助窗口：帮助窗口还开着的话，进程会继续驻留、应用像没退出
    if (!("__TAURI_INTERNALS__" in window)) return;
    let unlistenClose: (() => void) | undefined;
    void getCurrentWindow()
      .onCloseRequested(async () => {
        // 此 handler 之后的默认销毁动作由 Tauri 前端 API 执行，这里抛错会把它一并跳过。
        try {
          const help = await WebviewWindow.getByLabel("help");
          await help?.close();
        } catch (e) {
          console.warn("关闭帮助窗口失败，继续关闭主窗口", e);
        }
      })
      .then((un) => (unlistenClose = un));
    return () => unlistenClose?.();
  });
</script>

<div class="app">
  <Sidebar />
  <main class="content">
    <TopNav />
    {#if ui.workbench === "archive"}
      <SetupCard />
    {:else if ui.workbench === "replace"}
      <!-- 顶部不放提示行：替换台纵向高度紧张，提示统一由禁用按钮的悬停说明与状态栏承担 -->
      <!-- 与存档台同构：顶行双卡 + 名单卡直接作为 .content 的子项（间距统一走 .content 的 gap），
           名单卡靠 flex:1 吃剩余高度；<1100 双卡上下堆叠（app.css 的 wb-write 断点）。 -->
      <div class="wb-write">
        <ReplacePanel />
        <!-- .viewer-card 同时是窄栏容器查询锚点，单人替换卡据此感知本栏宽度。 -->
        <PlayerViewer />
      </div>
    {:else}
      <ImageAiPanel />
    {/if}
    <!-- 名单/快照卡只渲染一份，两个工作台复用同一实例：切存档台↔替换台不销毁重建，
         名单流不重新拉取、分页/搜索/排行现场原样保留；只有切去 AI 台才卸载（靠 appStore 的
         视图态持久化恢复）。列宽/列集两个工作台完全一致，无工作台特例 -->
    {#if ui.workbench !== "ai"}
      <RosterSnapshotTabs bind:view={appStore.rtfPreview} />
    {/if}
  </main>
  <StatusBar />
</div>

<!-- 浮在最上层，由 ui.logOpen 控制显隐，故置于主布局之外。 -->
<LogDrawer />
