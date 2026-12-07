<!-- SnapshotPreview · 快照预览：展示「读取快照」解析出的存档快照映射（UID / 头像相对路径 / 头像图）
     样式对齐名单预览（同款工具条与表格，行高由文本行决定，头像图不撑高行）
     后端一次给全量条目（uid + 相对路径），分页/搜索在前端；实际图片路径按当前页批量解析——
     整表几万条逐一探测文件开销太大。头像的「读字节 → 建 blob → 回收」走共用 createAvatarBlobs，
     缩略图与放大气泡走共用 AvatarThumb（两处实现都与名单预览同一份，本组件只把路径交出去） -->
<script lang="ts">
  import { api } from "../../services/api";
  import { appStore, tip } from "../../stores/app.svelte";
  import { createAvatarBlobs } from "../../avatarBlobs.svelte"; // 头像 blob 加载器（名单/快照/球员查看卡共用）
  import { t } from "../../text"; // 全局文案常量
  import { showError } from "../../ui/dialog";
  import { createPagedResource, type PagedResource } from "../../ui/pagedResource.svelte"; // 本地分页骨架
  import { buildRowKeys } from "../../ui/rowKeys"; // 行身份键（重复 UID 时区分行）
  import Icon from "../../ui/Icon.svelte";
  import TablePager from "./TablePager.svelte"; // 分页器（与名单预览共用）
  import AvatarThumb from "../shared/AvatarThumb.svelte"; // 头像缩略图 + 放大气泡（与名单预览共用）
  import type { SnapshotEntry } from "../../types";
  import { enqueuePlayers, imageaiStore, toggleSelect, toggleSelectPage } from "../../stores/imageai.svelte";
  import { message } from "@tauri-apps/plugin-dialog";

  const blobs = createAvatarBlobs(); // 本页头像图的 blob 账（翻页换代、卸载回收都在其内部）

  const snap = $derived(appStore.displaySnapshot); // 展示层：浏览态优先，统一取自 store getter
  // 「读取快照」有两个入口：存档 config.xml（.user 下的快照副本）与头像包 config.xml（live 映射）。
  // 只有最近一次已读路径命中当前展示档/组的其中一份时才可读——浏览切档/切组后旧路径不再算数，
  // 避免拿别的档的快照充数。
  const saveXmlPath = $derived(snap?.configXml?.path ?? "");
  const packXmlPath = $derived(snap?.packConfigXml?.path ?? "");
  const xmlPath = $derived(
    appStore.snapshotReadPath &&
      (appStore.snapshotReadPath === saveXmlPath || appStore.snapshotReadPath === packXmlPath)
      ? appStore.snapshotReadPath
      : "",
  );
  const imgDir = $derived(snap?.currentGroup ?? ""); // 头像相对路径的根（当前展示组的头像包）
  // 可读态：最近一次「读取快照」的是当前可见的某一份 config.xml
  const readable = $derived(!!xmlPath);

  // 随机人筛选（与名单预览同款，仅拓展名单显示）：'any' 任意 / 'yes' 仅随机人 / 'no' 仅真实球员。
  // 判据同为 uid 的 r- 前缀——config.xml 的 to 字段就是名单里的 UID 原文，两种表口径一致。
  let newgenFilter = $state<"any" | "yes" | "no">("any");
  const isExtRoster = $derived(appStore.lastRtfScan?.detailed ?? false);
  // 生效筛选：非拓展名单（下拉被隐藏）时强制按「任意」，避免旧筛选残留在视图里
  const newgenQuery = $derived<"any" | "yes" | "no">(isExtRoster ? newgenFilter : "any");

  // ---- 本地分页骨架：后端一次给全量条目，UID 搜索与随机人筛选都在前端内存完成，翻页不产生请求 -----------------------
  //      （显式标注 paged 类型：select 闭包引用 paged，否则 TS 判定循环推断）
  let paneEl = $state<HTMLElement | undefined>(undefined);
  const paged: PagedResource<SnapshotEntry> = createPagedResource<SnapshotEntry>({
    fetch: () => api.querySnapshot(xmlPath),
    resetKey: () => `${xmlPath}|${appStore.snapshotVersion}`, // 换路径/重读快照都算换代
    pane: () => paneEl, // 每页行数随面板高度自适应（无行数常量）
    shouldLoad: () => readable, // 未读取时只留引导空态，不查询
    onReset: () => {
      blobs.clear(); // 换快照：旧头像图一并作废回收
      newgenFilter = "any"; // 新快照也从「任意」看起
    },
    select: (entries) => {
      let out = entries;
      const search = paged.search.trim().toLowerCase();
      if (search) out = out.filter((e) => e.uid.toLowerCase().includes(search));
      if (isExtRoster && newgenQuery !== "any") {
        const want = newgenQuery === "yes";
        out = out.filter((e) => e.uid.startsWith("r-") === want);
      }
      return out;
    },
    onError: (e) => {
      showError(e);
      return [];
    },
  });

  // ---- 视图态持久化（与 appStore.snapshotViewState 双向同步） -----------------------------------------------------
  // 与 PlayersTable 同理：构造 effect 先 reset，这里完整恢复，最后才声明写回 effect。
  $effect(() => {
    const ss = appStore.snapshotViewState;
    paged.page = ss.page;
    paged.search = ss.search;
    paged.searchDraft = ss.searchDraft;
    newgenFilter = ss.newgenFilter;
  });
  $effect(() => {
    const ss = appStore.snapshotViewState;
    ss.page = paged.page;
    ss.search = paged.search;
    ss.searchDraft = paged.searchDraft;
    ss.newgenFilter = newgenFilter;
  });

  // ---- 行身份：UID 不足以区分行（config.xml 里同一个 to 可以有多条 from）-----------------------------------------
  // 身份分两级，各管一件事，不再混用同一把键：
  //  · rowKey（行身份）：承载资源——图片路径、缩略图、气泡，重复 UID 的两行各看各的图（此前按 uid 存，
  //    后解析的那条会覆盖前一条，两行显示同一张图）；
  //  · uid（球员身份）：承载业务——勾选、入队。同一球员的两条映射勾一条即勾这个球员，
  //    入队按 UID 去重，不会为同一球员生成两遍，也与名单预览的勾选键天然一致。
  // rowKey 取「首现 = uid，重复 = uid#n」：无重复（绝大多数快照）时与 uid 完全相同，不改变任何既有行为。
  const rowKeyOf = $derived(buildRowKeys(paged.result, (e) => e.uid));
  /** 取某条快照条目的行身份（WeakMap 命中即行键；理论兜底回 uid）。 */
  const keyOf = (e: SnapshotEntry) => rowKeyOf.get(e) ?? e.uid;

  // ---- 勾选列与「加入队列」（与名单预览同口径：全选跨页、提交按全部筛选结果中勾选行） -------------------------------
  // 快照条目只有 uid（无姓名），入队前需按 uid 回填姓名；查不到的条目以 uid 代替姓名展示。
  // 【一次遍历出三个值 + 无勾选短路】与名单预览的 selectionStats 同款：不再为全部筛选行派生一份 uid 数组
  // 再 filter/every/some 各扫一遍；勾选稀疏，一个都没选时直接短路（大快照下每次重算都省一次全量遍历）。
  const selectionStats = $derived.by(() => {
    if (imageaiStore.selectedCount === 0) return { selected: 0, all: false, some: false };
    const filtered = paged.filtered;
    let selected = 0;
    for (const e of filtered) if (imageaiStore.selectedInTable[e.uid]) selected += 1;
    return { selected, all: filtered.length > 0 && selected === filtered.length, some: selected > 0 };
  });
  const selectedCount = $derived(selectionStats.selected);
  const allSelected = $derived(selectionStats.all);
  const someSelected = $derived(selectionStats.some);

  function onPageAll(v: boolean) {
    toggleSelectPage(paged.filtered.map((e) => e.uid), v);
  }

  /** 把勾选的快照条目加入批量生成队列：先按 uid 回填姓名，再组装入队。 */
  async function onEnqueue() {
    // 按 UID 去重：同一球员的多条映射勾中是同一个球员，只入队一次（否则会为同一人排两遍生图）
    const uids = [
      ...new Set(paged.filtered.filter((e) => imageaiStore.selectedInTable[e.uid]).map((e) => e.uid)),
    ];
    if (uids.length === 0) return;
    let nameByUid: Record<string, string> = {};
    try {
      const recs = await api.queryPlayersByUids(uids);
      for (const r of recs) nameByUid[r.uid] = r.name;
    } catch {
      // 名单缓存未就绪时查不到姓名：用 uid 代替，不阻断入队
    }
    const rows = uids.map((uid) => ({ uid, name: nameByUid[uid] || uid }));
    try {
      const n = await enqueuePlayers(rows);
      await message(t.gen.queue.enqueued(n), { title: t.dialog.info });
    } catch (e) {
      await showError(e);
    }
  }

  // 当前页条目的实际图片路径（按页向后端批量解析；键 = 行身份 rowKey，重复 UID 不串图）
  let imgPaths = $state<Record<string, string>>({});
  let resolveToken = 0;
  async function loadPaths(entries: SnapshotEntry[]) {
    const mine = ++resolveToken;
    try {
      const got = await api.querySnapshotImages(imgDir, entries.map((e) => e.relPath));
      if (mine !== resolveToken) return; // 页已翻走：晚到的解析结果作废
      const wanted: Record<string, string> = {};
      entries.forEach((e, i) => {
        const p = got[i];
        // 按行键存：重复 UID 的两行各留自己的路径（按 uid 存会互相覆盖，两行显示同一张图）
        if (p) wanted[keyOf(e)] = p; // 包内找不到图片的条目不发请求，留无图占位
      });
      imgPaths = wanted;
      void blobs.load(wanted); // 把本页头像路径交给共用 blob 加载器（就绪一张出现一张）
    } catch (e) {
      if (mine === resolveToken) showError(e);
    }
  }

  // 页码/筛选变化 → 当前页条目变化 → 只为这一页解析并装载头像；imgDir 切组也随之重解析
  $effect(() => {
    void loadPaths(paged.view.items);
  });
</script>

<!-- 与名单预览同款布局：工具条 + 滚动表格；未读取时只显示引导空态 -->
<div class="table-pane" bind:this={paneEl}>
  {#if readable}
    <!-- 平铺 + 自然换行：放得下就同排，放不下才换行（与名单预览同款）；分页器自带贴右 -->
    <div class="table-toolbar">
      <div class="search">
        <Icon name="search" />
        <input
          type="search"
          placeholder={t.snapshot.searchPlaceholder}
          bind:value={paged.searchDraft}
          oninput={() => paged.commitSearch()}
          onkeydown={(e) => {
            if (e.key === "Enter") paged.commitSearch(true);
          }}
          onblur={() => paged.commitSearch(true)}
          aria-label={t.snapshot.searchPlaceholder}
        />
      </div>
      <!-- 随机人筛选：与名单预览同款（仅拓展名单显示，默认「任意」）；改筛选即回第 1 页 -->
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
      <!-- 加入队列：按全部筛选结果中勾选数计数（与名单预览同口径），无勾选时禁用 -->
      <button class="btn" disabled={selectedCount === 0} onclick={onEnqueue}>
        {t.gen.queue.addBtn(selectedCount)}
      </button>
      <!-- 分页器（含快速跳页）与名单预览共用同一组件，样式/行为单点维护 -->
      <TablePager bind:page={paged.page} totalPages={paged.totalPages} />
    </div>
  {/if}

  {#if !readable}
    <div class="empty">
      <Icon name="file" stroke={1.8} />
      <p>{t.snapshot.readHint}</p>
    </div>
  {:else if paged.view.items.length > 0}
    <div class="table-scroll">
      <!-- fixed 布局（见 style）：列宽全由 colgroup 定，长路径只截断不撑宽表格；
           UID/头像列定宽，相对路径列吃满剩余宽度 -->
      <table class="grid fixed">
        <colgroup>
          <col class="w-sel" />
          <col class="w-uid" />
          <col />
          <col class="w-thumb" />
        </colgroup>
        <thead>
          <tr>
            <!-- 首列勾选框：表头复选 = 全选/取消全部筛选结果（跨页） -->
            <th class="static c sel-col">
              <input
                type="checkbox"
                aria-label={t.gen.queue.selectAllPlayersAria}
                checked={allSelected}
                indeterminate={someSelected && !allSelected}
                onchange={(e) => onPageAll(e.currentTarget.checked)}
              />
            </th>
            <th
              >{t.snapshot.colUid}<span class="muted">（{t.snapshot.recordCount(paged.view.total)}）</span></th
            >
            <th>{t.snapshot.colPath}</th>
            <th>{t.snapshot.colImage}</th>
          </tr>
        </thead>
        <tbody>
          <!-- 行键 = 行身份（rowKey）：同一 UID 的多条映射各有自己的键，翻页/筛选后 DOM 也能复用正确的行 -->
          {#each paged.view.items as e (keyOf(e))}
            <tr>
              <td class="c sel-col">
                <input
                  type="checkbox"
                  aria-label={t.gen.queue.selectPlayerAria(e.uid)}
                  checked={!!imageaiStore.selectedInTable[e.uid]}
                  onchange={(ev) => toggleSelect(e.uid, ev.currentTarget.checked)}
                />
              </td>
              <td class="mono">{e.uid}</td>
              <td class="mono path" use:tip={e.relPath}>{e.relPath}</td>
              <!-- c av：与名单预览的头像列同款（居中 + line-height:0 消除基线降部，见 app.css 的 td.av）。
                   缩略图与放大气泡走共用组件，路径/缩略图按行键取（重复 UID 不串图），气泡文案仍用 uid -->
              <td class="c av">
                <AvatarThumb
                  itemKey={e.uid}
                  url={blobs.urls[keyOf(e)]}
                  path={imgPaths[keyOf(e)]}
                  groupKey={imgDir}
                  placeholder={t.snapshot.noImage}
                />
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {:else}
    <div class="empty">
      <!-- 图标与文案同判据：防抖 250ms 内草稿已输入但 search 未生效，图标也得显示「搜索无匹配」 -->
      <Icon name={paged.search || paged.searchDraft.trim() ? "search" : "file"} stroke={1.8} />
      <p>{paged.search || paged.searchDraft.trim() ? t.snapshot.noMatchHint : t.snapshot.emptyHint}</p>
    </div>
  {/if}
</div>

<style>
  /* 注：.table-pane 已收进 app.css 表格原语（与名单预览同款） */

  /* 固定表布局：列宽只认 colgroup（内容不再反过来影响列宽），长路径由 .path 截断，
     表格恒等于容器宽度、不产生横向滚动。不给宽度的第 2 列吃满剩余宽度。 */
  table.grid.fixed {
    table-layout: fixed;
  }
  /* 列宽（fixed 下即实际宽度）：UID 列要连表头的「（N 条）」一起装下（≈127px）；
     头像列容 60px 缩略图 + 单元格内边距 */
  .w-sel {
    width: 30px; /* 勾选框列：14px 复选框 + 单元格内边距（与名单预览同宽） */
  }
  .w-uid {
    width: 152px;
  }
  .w-thumb {
    width: 96px;
  }
  /* 路径列长串省略号，悬停看全文（fixed 布局下不需要 max-width 抑制撑宽） */
  td.path {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
</style>
