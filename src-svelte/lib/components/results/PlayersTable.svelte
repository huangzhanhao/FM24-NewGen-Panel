<!-- PlayersTable · 名单预览表格：分页、搜索、点表头排序；后端分块流式给全量（每块到达即追加显示），分页/筛选/排序都在前端
     可读判据与快照预览同款：后端名单缓存未填上（既没「扫描RTF」也没跑过替换）时
     不渲染工具条（搜索框/筛选/分页器），只留引导空态 -->
<script lang="ts">
  import { api } from "../../services/api";
  import { showError } from "../../ui/dialog"; // 查询失败要弹窗，否则 rejection 被静默吞掉
  import { message } from "@tauri-apps/plugin-dialog"; // 「加入队列」成功提示（与 ImageAiPanel 保存同款）
  import { appStore, basedValue, filterPlayers, personKindGroup, resetRosterView, rowFormatOf, tip } from "../../stores/app.svelte";
  import { ui } from "../../stores/ui.svelte"; // 「送生图」要切到 AI 生成头像工作台
  import {
    enqueuePlayers,
    imageaiStore,
    setSourcePlayer,
    toggleSelect,
    toggleSelectPage,
  } from "../../stores/imageai.svelte"; // 勾选与批量入队（队列动作转发见 store）
  import { createPagedResource, type PagedResource } from "../../ui/pagedResource.svelte"; // 本地分页骨架
  import { createAvatarSource } from "../../avatarBlobs.svelte"; // 头像路径查询 + 缩略图装载（与队列坞/球员源卡共用）
  import { t } from "../../text"; // 全局文案常量
  import Icon from "../../ui/Icon.svelte";
  import TablePager from "./TablePager.svelte"; // 分页器（与快照预览共用）
  import AvatarThumb from "../shared/AvatarThumb.svelte"; // 头像缩略图 + 放大气泡（与快照预览共用）
  import type { PlayerRecord } from "../../types";

  // ---- 列集：两个工作台完全一致 -------------------------------------------------------------
  // 名单卡在存档台与替换台都是 .content 的全宽子项，且复用同一实例；列集/列宽不做任何
  // 工作台特化（旧的 dense 精简列集已随替换台改全宽而移除）
  // 拓展列开关（原「次要列」）：打开补齐拓展字段列（拓展名单共 18 列），收起只留基础字段列。
  // 基础字段列（UID/姓名/国籍/第二国籍/发色/肤色/族裔码）与勾选/头像/送生图恒显示，不受它影响。
  // 默认展开；真实值由 appStore.rosterViewState.extCols 持久化并恢复。
  let extCols = $state(true);
  // 拓展字段列是否上屏：两处都由开关控制（存档台也收起开关，工具条组件与替换台对齐）
  const showExt = $derived(extCols);

  // 排序：null=不排序，保持 RTF 解析自然顺序（初始态）；点表头后按列名在前端本地排序
  // （uid/name/primaryNat/ethnicityCode，只在本组件的比较器里用，不再是后端协议值）
  let sortKey = $state<string | null>(null);
  let sortDesc = $state(false);

  // 随机人筛选（仅拓展名单显示）：'yes' 仅随机人 / 'no' 仅真实球员 / 'any' 任意（默认）
  // 默认「任意」保持名单自然顺序；.fm 全量名单前段是职员/真实球员（无随机人头像），
  // 需要只看有头像的随机人时手动切「仅随机人」即可。
  let newgenFilter = $state<"any" | "yes" | "no">("any");

  // 是否为拓展名单：跟随最近一次「扫描RTF」的识别结果（detailed=true 即拓展球员/职员名单）
  const isExtRoster = $derived(appStore.lastRtfScan?.detailed ?? false);
  // 生效筛选：非拓展名单（下拉被隐藏）时强制按「任意」，避免旧筛选残留在视图里
  const newgenQuery = $derived<"any" | "yes" | "no">(isExtRoster ? newgenFilter : "any");

  // 可读态：与快照预览同款判据——只认 store 的「后端名单缓存被填上」单点标记 rosterReady
  // 置真有两处（扫描RTF 成功 / 替换成功）；切档、切组、换名单导致作用域变化时由 store 作废
  const readable = $derived(appStore.rosterReady);

  // ---- 本地分页骨架：后端分块流式给全量（换代时起一条流），搜索/随机人筛选/排序/翻页都在前端内存完成 ----------------
  //      select 读组件本地状态（搜索词/筛选/排序），变化只重算 view，不产生任何请求
  //      （显式标注 paged 类型：select 闭包引用 paged，否则 TS 判定循环推断）
  let paneEl = $state<HTMLElement | undefined>(undefined);
  const paged: PagedResource<PlayerRecord> = createPagedResource<PlayerRecord>({
    // 流式：每块到达即追加进 result，首屏不必等 20 万行全部聚合（长任务随之切碎）
    fetchStream: (onBatch, isStale) => api.queryPlayersStream(onBatch, isStale),
    resetKey: () => appStore.rosterVersion,
    pane: () => paneEl, // 每页行数随面板高度自适应（无行数常量）
    onReset: () => {
      sortKey = null; // 新名单也从自然顺序看起
      sortDesc = false;
      newgenFilter = "any"; // 随机人筛选也复位到「任意」，新名单保持自然顺序看起
      resetRosterView(); // 视图过滤同样复位：新名单从「全部」看起
      extCols = true;    // 两个工作台都默认展开拓展列（统一）
      hasPlayer = false; // 混合名单判定随换代重算（按批累计，见上）
      hasStaff = false;
      hasDetailedAny = false; // 列集合同样随换代重算
      hasGenderAny = false;
      avatars.clear(); // 旧名单的头像路径与缩略图一并作废回收（新名单的图在装载 effect 里重取）
    },
    // 每批落地即累计类别与列集合：只扫新到的这一块，四类都命中后提前退出；不再对全量反复整表扫描
    onBatchData: (batch) => {
      if (batch === null) {
        hasPlayer = false;
        hasStaff = false;
        hasDetailedAny = false;
        hasGenderAny = false;
        return;
      }
      for (const r of batch) {
        if (personKindGroup(r) === "player") hasPlayer = true;
        else hasStaff = true;
        if (r.detailed) hasDetailedAny = true;
        if (r.detailed?.gender) hasGenderAny = true;
        if (hasPlayer && hasStaff && hasDetailedAny && hasGenderAny) break;
      }
    },
    select: (rows) => {
      let out = rows;
      const search = paged.search.trim();
      // 【流式追加的零拷贝快路】搜索为空、随机人筛选与视图筛选都是「任意/全部」、未排序时，
      // 直接把原数组交回去：每到一个 8192 行分块就复制十几万行没有意义，实测这是
      // 「读取完成后前端仍卡十几秒」的主要来源。
      if (!search && newgenQuery === "any" && appStore.rosterView === "all" && !sortKey) {
        return rows;
      }
      // 命中口径与单人替换卡共用 store 里的 filterPlayers（UID/姓名/国籍/俱乐部）
      if (search) out = filterPlayers(out, search);
      if (isExtRoster && newgenQuery !== "any") {
        const want = newgenQuery === "yes";
        out = out.filter((r) => r.uid.startsWith("r-") === want);
      }
      // 球员/职员视图过滤：纯本地重算，不产生请求（切换只复位页码，不 bump rosterVersion）
      if (appStore.rosterView !== "all") {
        out = out.filter((r) => personKindGroup(r) === appStore.rosterView);
      }
      if (sortKey) {
        // 【流式期间不排序】名单是 8192 一批连续交付的：每批都对已到达的全部行重排，
        // 累计是 O(n²·log n)，二十万行时会明显拖住主线程，且中间结果对用户没有意义。
        // 排序意图（sortKey/sortDesc）照常记录，载入完成（paged.loading=false）后统一排一次。
        if (paged.loading) return out;
        const key = sortKey;
        const val = (r: PlayerRecord) =>
          key === "name"
            ? r.name
            : key === "primaryNat"
              ? r.primaryNat
              : key === "ethnicityCode"
                ? r.ethnicityCode
                : r.uid;
        out = [...out].sort((a, b) => {
          const ord = val(a).localeCompare(val(b));
          return sortDesc ? -ord : ord;
        });
      }
      return out;
    },
    onError: (e) => {
      showError(e);
      return [];
    },
  });

  // ---- 视图态持久化（与 appStore.rosterViewState 双向同步） ---------------------------------------------------------
  // PagedResource 的构造 effect 会先 reset；随后这里完整恢复，最后才声明写回 effect。
  // 顺序不能倒：否则首次挂载会用局部默认值覆盖尚未恢复的 extCols/newgenFilter。
  $effect(() => {
    const rs = appStore.rosterViewState;
    paged.page = rs.page;
    paged.search = rs.search;
    paged.searchDraft = rs.searchDraft;
    sortKey = rs.sortKey;
    sortDesc = rs.sortDesc;
    newgenFilter = rs.newgenFilter;
    if (rs.extCols !== undefined) extCols = rs.extCols;
  });
  // 反向同步：视图态变化时写回 store（Svelte 的 runes 可以直接写属性触发追踪）。
  $effect(() => {
    const rs = appStore.rosterViewState;
    rs.page = paged.page;
    rs.search = paged.search;
    rs.searchDraft = paged.searchDraft;
    rs.sortKey = sortKey;
    rs.sortDesc = sortDesc;
    rs.newgenFilter = newgenFilter;
    rs.extCols = extCols;
  });

  // 混合名单判定：按缓存记录的人员类别（kind）派生，不按 formatCode——.fm 混合名单
  // 也是 extPlayer，只有两类记录都在场才渲染「球员/职员」视图切换（RTF 单格式名单自动隐藏）
  // 【按批累计】不在 derived 里对全量 result 反复 some()：流式追加时每个分块都会重算，
  // 十几万行 × 几十个分块 = 反复整表扫描（旧实现还会把每个对象惰性代理化），是读取卡顿的一大来源。
  let hasPlayer = $state(false);
  let hasStaff = $state(false);
  // 列集合同样按批累计：只看当前页会让混合名单翻页时表头与列数跳动（有的页有 detailed/gender，
  // 有的页没有）。累计后列集合在整个名单生命周期内稳定。
  let hasDetailedAny = $state(false);
  let hasGenderAny = $state(false);
  const mixedRoster = $derived(hasPlayer && hasStaff);

  // 第 15 列在混合名单下的局部口径（Q7）：表头随视图三态切换，单元格按行的人员类别取值；
  // RTF 单格式名单仍走 appStore.basedLabel/basedValue 全局单点（本组件不反向驱动全局 getter）
  const viewBasedLabel = $derived(
    appStore.rosterView === "player"
      ? t.table.colBased
      : appStore.rosterView === "staff"
        ? t.table.colJob
        : t.table.rosterViewMixedHeader,
  );

  /** 混合名单下第 15 列的行级取值：职员行读 preferredJob，球员行读 based（另一列在解析侧恒空）。 */
  function rowBasedValue(r: PlayerRecord): string {
    return (rowFormatOf(r) === "extStaff" ? r.detailed?.preferredJob : r.detailed?.based) ?? "";
  }

  /** 点表头排序：同一列切换升/降序，不同列切到该列并重置为升序（初始 null 时点任意列即按该列升序） */
  function sortBy(key: string) {
    if (sortKey === key) {
      sortDesc = !sortDesc;
    } else {
      sortKey = key;
      sortDesc = false;
    }
  }
  /** 可排序表头的键盘操作：Enter/Space 等价点击（th 靠 role=button + tabindex=0 保证键盘可达） */
  function onSortKey(e: KeyboardEvent, key: string) {
    if (e.key === "Enter" || e.key === " ") {
      e.preventDefault();
      sortBy(key);
    }
  }

  // 是否含详细信息：整份名单任一条有 detailed 就额外渲染那几列（按批累计，避免翻页时列跳动）
  const hasDetailed = $derived(hasDetailedAny);
  // 性别列：整份名单任一条带性别（拓展职员/新版拓展球员）才渲染，无性别字段时不占位
  const hasGender = $derived(hasGenderAny);

  /** 随机人列的标签配色：中文名单值为「是/否」，英文名单兼容 Yes/No；其余值原样显示不着色 */
  function newgenCls(v: string) {
    if (/否|no/i.test(v)) return "tag-no";
    if (/是|yes/i.test(v)) return "tag-yes";
    return "";
  }

  // ---- 勾选列与「加入队列」 -----------------------------------------------------------------------------------------
  // 勾选状态存 imageaiStore.selectedInTable（key=uid，翻页/切组/换名单都不清空——勾选跟随球员）
  // 【全选口径】表头全选作用于**全部筛选结果**（跨页）：勾选跟随球员，翻页不丢，因此全选必须覆盖
  // 所有筛选行而非仅当前页——否则用户点全选后翻到第 2 页发现没勾，体验割裂。
  // 「加入队列（N）」的 N 同样按全部筛选结果中已勾选数计，提交也只提交这些勾选行（跨页）。
  // 【一次遍历出三个值】不再派生 filteredUids：搜索每提交一次就为十几万行建一份 uid 数组纯属浪费；
  // 计数/全选/部分勾选同源，也不会出现「有勾选但全选未亮」的口径分叉。
  // 【无勾选时短路】流式追加的每个分块都会重算本 derived；勾选是稀疏的，绝大多数时候一个都没选，
  // 此时不必为全部过滤行逐个读 selectedInTable（十几万行 × 几十个分块是读取后卡顿的另一来源）。
  const selectionStats = $derived.by(() => {
    if (imageaiStore.selectedCount === 0) {
      return { selected: 0, all: false, some: false };
    }
    const filtered = paged.filtered;
    let selected = 0;
    for (const r of filtered) if (imageaiStore.selectedInTable[r.uid]) selected += 1;
    return { selected, all: filtered.length > 0 && selected === filtered.length, some: selected > 0 };
  });

  /** 表头全选/取消：作用于全部筛选结果（跨页），而非仅当前页 */
  function onPageAll(v: boolean) {
    toggleSelectPage(paged.filtered.map((r) => r.uid), v);
  }
  /** 把全部筛选结果中勾选的球员按工作台当前参数加入批量队列；成功后弹提示（条数） */
  async function onEnqueue() {
    const rows = paged.filtered
      .filter((r) => imageaiStore.selectedInTable[r.uid])
      .map((r) => ({ uid: r.uid, name: r.name }));
    if (rows.length === 0) return;
    try {
      const n = await enqueuePlayers(rows);
      await message(t.gen.queue.enqueued(n), { title: t.dialog.info });
    } catch (e) {
      await showError(e); // 缺模型/占位符未填充等组装错误也走统一弹窗
    }
  }

  // ---- 行尾「送生图」数据源入口 -------------------------------------------------------------------------------------
  /** 设为生图数据源并切 ui.workbench 去 AI 工作台；不碰 appStore.rtfPreview（Tab 选择是两工作台共享态，
   *  切回来仍停在原 Tab；但表内页码/搜索/排序是组件本地态，随本组件卸载回到初始） */
  function sendToGenerate(r: PlayerRecord) {
    setSourcePlayer(r.uid, r.name);
    ui.workbench = "ai";
  }

  // 第 15 列口径：RTF 单格式名单走 appStore 的 isStaffRoster/basedLabel/basedValue 单点；
  // .fm 混合名单走本组件的 viewBasedLabel/rowBasedValue 局部派生（见上方注释）

  // ---- 头像列：按球员 UID 批量取路径 + 装载缩略图（共用 createAvatarSource） ----------------------------------------
  // 查路径/令牌作废/blob 装载的骨架在 createAvatarSource 单点维护，本组件只剩两条本地策略：
  // 空页只清场不查询；批级失败（avatars.error）挂在「头像」列头 title 上——单张图取不到本来就静默，
  // 「命令挂了/载荷形状变了/没选头像包」与「这份名单真的没脸」不能长成同一个样子，
  // 否则整列空了用户没有任何线索可查
  const avatars = createAvatarSource();

  // 头像装载跟随当前页视图：页码/筛选/搜索变化都会重算 view，这里随之只装载本页的 uid；
  // 快照缓存收尾（snapshotVersion）后头像路径可能已变，一并重取。
  // 头像列恒显示（基础名单也有），故不再按 detailed 门控——头像路径出自快照/映射缓存，与名单格式无关。
  // 【为何要比对装载键】流式追加期间每次 result 变化都会重跑本 effect，而第一页内容通常没变；
  // avatars.load 是覆盖式（先 clear 再并发查），不设守卫就会每批把同一页头像清掉重装一遍。
  // 键 = 本页 uid 组合 + snapshotVersion；空页清场后同样记键，回到该页时会因键变化重新装载。
  let avatarKey = "";
  $effect(() => {
    const uids = paged.view.items.map((r) => r.uid);
    const key = `${uids.join("|")}@${appStore.snapshotVersion}`;
    if (key === avatarKey) return;
    avatarKey = key;
    if (uids.length) void avatars.load(uids);
    else avatars.clear();
  });
</script>

{#snippet sortIcon(key: string)}
  <!-- 当前排序列的方向指示：线性 chevron 图标（初始不排序，无任何箭头） -->
  {#if sortKey === key}
    <Icon name={sortDesc ? "chevronDown" : "chevronUp"} class="sort-ic" stroke={2.4} />
  {/if}
{/snippet}

<!-- 工具条：搜索框 + 加入队列 + 随机人筛选 + 总条数 + 右侧分页；readable 为假时整块不渲染
     （与快照预览的 {#if readable} 同款）。组件根是纵向 flex，撑满卡片正文高度 -->
<!-- 表格面板：工具条 + 滚动表格（面板交给 paged 做行数自适应） -->
<div class="table-pane" bind:this={paneEl}>
  {#if readable}
    <!-- 平铺 + 自然换行：放得下就同排（存档台一整排），放不下才换行；分页器自带贴右 -->
    <div class="table-toolbar">
      <!-- 搜索框：外观由 app.css 的 .search 单点定义（与单人替换卡同款），命中口径见 store.filterPlayers。
           输入只改草稿（searchDraft），停顿 250ms / 回车 / 清空 / 失焦才提交给 paged.search 重算——
           大名单上每按键整表过滤会明显掉帧，提交时机收敛在 pagedResource 单点。 -->
      <div class="search">
        <Icon name="search" />
        <input
          type="search"
          placeholder={t.table.searchPlaceholder}
          bind:value={paged.searchDraft}
          oninput={() => paged.commitSearch()}
          onkeydown={(e) => {
            if (e.key === "Enter") paged.commitSearch(true);
          }}
          onblur={() => paged.commitSearch(true)}
          aria-label={t.table.searchPlaceholder}
        />
      </div>
      <!-- 随机人筛选：仅拓展名单显示，默认「任意」 -->
      {#if isExtRoster}
        <label class="newgen-filter">
          <span class="muted small">{t.table.newgenFilterLabel}</span>
          <select bind:value={newgenFilter} onchange={() => (paged.page = 0)} aria-label={t.table.newgenFilterLabel}>
            <option value="any">{t.table.newgenAny}</option>
            <option value="yes">{t.table.newgenYes}</option>
            <option value="no">{t.table.newgenNo}</option>
          </select>
        </label>
      {/if}
      <!-- 球员/职员视图切换：仅混合名单（两类记录都在场）显示；切换只回第 1 页，不触发重取 -->
      {#if mixedRoster}
        <label class="newgen-filter">
          <span class="muted small">{t.table.rosterViewLabel}</span>
          <select bind:value={appStore.rosterView} onchange={() => (paged.page = 0)} aria-label={t.table.rosterViewLabel}>
            <option value="all">{t.table.rosterViewAll}</option>
            <option value="player">{t.table.rosterViewPlayer}</option>
            <option value="staff">{t.table.rosterViewStaff}</option>
          </select>
        </label>
      {/if}
      <!-- 加入队列：按全部筛选结果中勾选数计数（口径见脚本内注释），无勾选时禁用；排在随机人筛选右侧 -->
      <button class="btn sm" disabled={selectionStats.selected === 0} onclick={onEnqueue}>
        {t.gen.queue.addBtn(selectionStats.selected)}
      </button>
      <!-- 拓展列开关（仅拓展名单显示）：打开补齐拓展字段列（共 18 列），
           收起只留基础字段列；基础字段列与勾选/头像/送生图不受开关影响。
           存档台/替换台工具条组件对齐，默认展开，状态由 appStore.rosterViewState.extCols 持久化 -->
      {#if hasDetailed}
        <label class="switch">
          <input type="checkbox" bind:checked={extCols} />
          <span class="track"></span>{t.table.extCols}
        </label>
      {/if}
      <!-- 分页器（含快速跳页）与快照预览共用同一组件，样式/行为单点维护 -->
      <TablePager bind:page={paged.page} totalPages={paged.totalPages} />
    </div>
    <!-- 流式载入期间点了排序：明确告知「已记下意图、稍后生效」，不让人以为点击无效 -->
    {#if sortKey && paged.loading}
      <p class="hint small sort-pending">{t.table.sortPending}</p>
    {/if}
  {/if}

  <!-- 三层结构：缓存未填上 → 引导空态；有数据 → 表格；已填上但当前筛选无结果 → 提示文案（与快照预览同款） -->
  {#if !readable}
    <div class="empty">
      <Icon name="folder" stroke={1.8} />
      <p>{t.table.emptyHint}</p>
    </div>
  {:else if paged.view.items.length > 0}
    <div class="table-scroll">
      <table class="grid">
        <!-- 列宽档位见 style 的列宽分区：长文本列（姓名/俱乐部/所在地）吃剩余空间，码值/数值列收窄居中
             首列勾选框与末列「送生图」都是固定窄列；
             列槽位与下方 thead/tbody 的条件一一对应（拓展字段列由「拓展列」开关控制） -->
        <colgroup>
          <col class="w-sel" />
          <col class="w-uid" />
          <col class="w-nat" />
          <col class="w-nat2" />
          <col class="w-name" />
          <!-- 头像列恒显示（应用列，与名单格式无关）：紧跟姓名列 -->
          <col class="w-avatar" />
          <col class="w-code" />
          <col class="w-code" />
          <col class="w-code" />
          {#if hasDetailed && showExt}
            <col class="w-code" />
            <col class="w-tag" />
            {#if hasGender}<col class="w-code" />{/if}
            <col class="w-code" />
            <col class="w-height" />
            <col class="w-club" />
            <col class="w-based" />
            <col class="w-code" />
            <col class="w-code" />
            <col class="w-rca" />
          {/if}
          <col class="w-gen" />
        </colgroup>
        <thead>
          <tr>
            <!-- 可排序表头：onclick=sortBy + sortIcon snippet 渲染升降序 chevron；
                 role=button + tabindex=0 + onkeydown 让键盘用户也能排序
                 排序键（'uid'/'primaryNat'/'name'/'ethnicityCode'）只在本组件的比较器里用，不是后端协议值
                 static 类=不可排序列，默认光标；c 类=紧凑列居中 -->
            <!-- 首列勾选框：表头复选 = 全选/取消全部筛选结果（跨页，indeterminate 表达部分勾选）；
                 aria-label 提供读屏文案（不造 label/for，避免为每行生成唯一 id） -->
            <th class="static c sel-col">
              <input
                type="checkbox"
                aria-label={t.gen.queue.selectAllPlayersAria}
                checked={selectionStats.all}
                indeterminate={selectionStats.some && !selectionStats.all}
                onchange={(e) => onPageAll(e.currentTarget.checked)}
              />
            </th>
              <th
                role="button"
                tabindex="0"
                onclick={() => sortBy("uid")}
                onkeydown={(e) => onSortKey(e, "uid")}
                use:tip={t.table.colUid}
                >{t.table.colUid}<span class="muted">（{t.table.recordCount(paged.view.total)}）</span>{@render sortIcon(
                  "uid",
                )}</th
              >
            <th
              role="button"
              tabindex="0"
              onclick={() => sortBy("primaryNat")}
              onkeydown={(e) => onSortKey(e, "primaryNat")}
              use:tip={t.table.colNat}>{t.table.colNat}{@render sortIcon("primaryNat")}</th
            >
            <th class="static">{t.table.col2ndNat}</th>
            <th
              role="button"
              tabindex="0"
              onclick={() => sortBy("name")}
              onkeydown={(e) => onSortKey(e, "name")}
              use:tip={t.table.colName}>{t.table.colName}{@render sortIcon("name")}</th
            >
            <!-- 头像列恒显示（紧跟姓名） -->
            <th class="static c" use:tip={avatars.error ? t.table.avatarFailHint(avatars.error) : undefined}>
              {t.table.colAvatar}{#if avatars.error}<span class="avatar-warn" aria-hidden="true">!</span>{/if}
            </th>
            <th class="static c">{t.table.colHair}</th>
            <th class="static c">{t.table.colColor}</th>
            <th
              role="button"
              tabindex="0"
              class="c"
              onclick={() => sortBy("ethnicityCode")}
              onkeydown={(e) => onSortKey(e, "ethnicityCode")}
              use:tip={t.table.colEth}>{t.table.colEth}{@render sortIcon("ethnicityCode")}</th
            >
            <!-- 拓展字段列（仅拓展名单有，由「拓展列」开关控制）：顺序=肤色/随机人/性别/年龄/
                 身高/俱乐部/所在地(偏好工作)/能力/潜力/R.C.A。基础字段列与勾选/头像/送生图恒显示 -->
            {#if hasDetailed && showExt}
              <th class="static c">{t.table.colSkin}</th>
              <th class="static c">{t.table.colNewgen}</th>
              {#if hasGender}
                <th class="static c">{t.table.colGender}</th>
              {/if}
              <th class="static c">{t.table.colAge}</th>
              <th class="static c">{t.table.colHeight}</th>
              <th class="static">{t.table.colClub}</th>
              <th class="static">{mixedRoster ? viewBasedLabel : appStore.basedLabel}</th>
              <th class="static c">{t.table.colCa}</th>
              <th class="static c">{t.table.colPa}</th>
              <th class="static c">{t.table.colRca}</th>
            {/if}
            <!-- 末列「送生图」操作列：基础/拓展名单都有，表头留白（按钮自带读屏文案） -->
            <th class="static c" use:tip={t.gen.source.sendBtn}></th>
          </tr>
        </thead>
        <tbody>
          <!-- 以 uid 为键，便于 Svelte 复用 DOM 行 -->
          {#each paged.view.items as r (r.uid)}
            <tr>
              <td class="c sel-col">
                <input
                  type="checkbox"
                  aria-label={t.gen.queue.selectPlayerAria(r.name)}
                  checked={!!imageaiStore.selectedInTable[r.uid]}
                  onchange={(e) => toggleSelect(r.uid, e.currentTarget.checked)}
                />
              </td>
              <td class="mono">{r.uid}</td>
              <td>{r.primaryNat}</td>
              <td>{r.secNat}</td>
              <td use:tip={r.name}>{r.name}</td>
              <!-- 头像列恒显示（紧跟姓名）：按 UID 从后端快照/映射缓存取图，无映射或图不在包内显示 — -->
              <td class="c">
                <!-- 缩略图 + 悬停/点击放大气泡：加载与交互都在共用组件里，这里只交路径与图片 URL -->
                <AvatarThumb
                  itemKey={r.uid}
                  url={avatars.urls[r.uid]}
                  path={avatars.paths[r.uid] ?? undefined}
                  groupKey={appStore.snapshot?.currentGroup}
                />
              </td>
              <td class="c">{r.hairLength}</td>
              <td class="c">{r.hairColor}</td>
              <td class="c">{r.ethnicityCode}</td>
              <!-- 拓展字段列（空值显示 —） -->
              {#if hasDetailed && showExt}
                {@const d = r.detailed}
                <td class="c">{d?.skinCode || "—"}</td>
                <td class="c">
                  {#if d?.isNewgen}
                    <span class={newgenCls(d.isNewgen)}>{d.isNewgen}</span>
                  {:else}—{/if}
                </td>
                {#if hasGender}<td class="c">{d?.gender || "—"}</td>{/if}
                <td class="c">{d?.age || "—"}</td>
                <td class="c">{d?.height || "—"}</td>
                <td use:tip={d?.club ?? ""}>{d?.club || "—"}</td>
                <td use:tip={mixedRoster ? rowBasedValue(r) : basedValue(r.detailed)}
                  >{(mixedRoster ? rowBasedValue(r) : basedValue(r.detailed)) || "—"}</td
                >
                <td class="c">{d?.ca || "—"}</td>
                <td class="c">{d?.pa || "—"}</td>
                <td class="c">{d?.rca || "—"}</td>
              {/if}
              <!-- 行尾「送生图」：设为数据源并切到 AI 生图；已是数据源的球员按钮变「已选」描边高亮 -->
              <td class="c">
                <button
                  class="btn sm gen-send"
                  class:on={imageaiStore.sourcePlayer?.uid === r.uid}
                  use:tip={t.gen.source.sendTitle(r.name)}
                  onclick={() => sendToGenerate(r)}
                >
                  {imageaiStore.sourcePlayer?.uid === r.uid ? t.gen.source.sent : t.gen.source.sendBtn}
                </button>
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {:else}
    <div class="empty">
      <Icon name="search" stroke={1.8} />
      <!-- 判据带上草稿：输入后到防抖生效前（<250ms）表格已按旧词无结果，此时说「没有匹配」才对得上屏幕；
           只看已生效的 paged.search 会在这段时间显示「还没有名单」之类的空态文案。 -->
      <p>{paged.search || paged.searchDraft.trim() ? t.table.noMatchHint : appStore.rosterView !== "all" ? t.table.rosterViewEmpty : t.table.emptyHint}</p>
    </div>
  {/if}
</div>

<style>
  /* 注：.newgen-filter（随机人筛选）已收进 app.css 表格章节——名单/快照两表共用 */

  /* ---- 列宽（auto 布局下为建议宽度，姓名/俱乐部/所在地会分吃剩余空间；总宽超出则横向滚动）----
     恒显示 10 列（勾选/UID/国籍/第二国籍/姓名/发色/肤色/族裔码/头像/送生图）建议宽合计 ≈598
     （码值三列表头即 40/40/52，实际 ≈610）≤ 窄栏 ≈621，替换台默认不横滚——为此把勾选/国籍/第二国籍/
     姓名/头像各收了几个像素（头像列由拓展列转为恒显示）；打开「拓展列」后追加拓展字段列（共 18 列），
     此时横滚是预期行为。UID 建议宽按表头「UID（N 条）」实测需求定（文字 ≈87 + 内边距 16 + 排序箭头 14），不能再收 */
  .w-sel {
    width: 30px; /* 勾选框列：14px 复选框 + 单元格内边距 */
  }
  .w-uid {
    width: 120px;
  }
  .w-nat {
    width: 44px;
  }
  .w-nat2 {
    width: 64px; /* 表头「第二国籍」四个字即为下限 */
  }
  .w-name {
    width: 120px;
  }
  .w-code {
    width: 36px;
  }
  .w-avatar {
    width: 48px; /* 30px 缩略图 + 单元格内边距 */
  }
  .w-tag {
    width: 64px;
  }
  .w-height {
    width: 76px;
  }
  .w-club {
    width: 150px;
  }
  .w-based {
    width: 158px;
  }
  .w-rca {
    width: 56px;
  }
  .w-gen {
    width: 64px; /* 行尾「送生图」按钮列：固定窄列 */
  }
  /* 已是数据源的行按钮：主题色描边高亮（两主题各自取色） */
  .gen-send.on {
    border-color: var(--accent);
    color: var(--accent);
  }
  /* 不可排序列：去掉全局 table.grid th 的手型指针 */
  th.static {
    cursor: default;
  }
  /* 紧凑码值/数值列内容居中（text-align 不能设在 col 上，必须落在单元格） */
  th.c,
  td.c {
    text-align: center;
  }
  /* 头像列批量取数失败的角标：给列头 title 里那个原因一个可见落点 */
  .avatar-warn {
    color: var(--warn);
    font-weight: var(--fw-bold);
    margin-left: 3px;
  }
  /* 流式期间的排序提示：工具条下一行弱化文本，不额外占表格滚动盒高度 */
  .sort-pending {
    margin: 0;
    flex: none;
    padding: 0 var(--sp-4);
  }

  /* 注：.table-pane 已收进 app.css 表格原语（名单、快照两卡同款） */
</style>
