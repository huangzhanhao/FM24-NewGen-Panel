<!-- RosterSnapshotTabs · 名单预览 / 快照预览的二选一视图卡：存档资料台与替换台共用同一实例
     （由 App.svelte 渲染在工作台条件之外，切台不销毁、名单流不重取）
     Tab 选择两处共用同一份 appStore.rtfPreview（经 bind:view 由使用方注入）；
     表内视图态（页码/搜索/排序/列展开）持久化在 appStore，卸载重建后可恢复
     卡片几何（内边距/Tab 行留白/列宽）两个工作台完全一致，无 dense 之类的特例 -->
<script lang="ts">
  import PlayersTable from "./PlayersTable.svelte";
  import SnapshotPreview from "./SnapshotPreview.svelte";
  import { t } from "../../text"; // 全局文案常量

  let { view = $bindable() }: { view: "table" | "snapshot" } = $props();
</script>

<div class="card grow">
  <div class="seg-tabs">
    <button class:active={view === "table"} onclick={() => (view = "table")}>{t.results.tabTable}</button>
    <button class:active={view === "snapshot"} onclick={() => (view = "snapshot")}>{t.results.tabSnapshot}</button>
  </div>
  <div class="card-body">
    <!-- 条件渲染：切 Tab 即卸载，本地搜索/页码/排序随之重置（Tab 选择本身存在 appStore，不受影响） -->
    {#if view === "table"}
      <PlayersTable />
    {:else}
      <SnapshotPreview />
    {/if}
  </div>
</div>
