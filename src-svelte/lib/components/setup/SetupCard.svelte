<!-- SetupCard · “当前任务”卡片：展示头像包与名单来源路径，提供完整性检查、名单扫描与快照读取 -->
<script lang="ts">
  import { open, ask } from "@tauri-apps/plugin-dialog"; // open=文件/目录选择框；ask=确认框
  import { api } from "../../services/api";
  import { showError } from "../../ui/dialog";
  import { t } from "../../text"; // 全局文案常量
  import { pinScrollEnd } from "../../ui/actions"; // 把长路径钉到最右的 action
  import Icon from "../../ui/Icon.svelte";
  import { appStore, applySnapshot, markRosterFilled, markSnapshotRead, refreshPackProbe, runTask, tip } from "../../stores/app.svelte";
  import { writeBusy } from "../../stores/imageai.svelte";
  import type { IntegrityResult } from "../../types";

  let integrity = $state<IntegrityResult | null>(null); // null = 未检查
  /** 名单扫描失败后的一行告知：明确「现在看到的仍是上一份缓存」以及它的来源与条数。
   *  来源/条数一律读 store（appStore.rosterSource / lastRtfScan），不在这里另存快照。 */
  let scanFail = $state<string | null>(null);

  // 展示态统一取自 store getter：核心规则单点维护，busy / browseMode 全局一致
  const snap = $derived(appStore.displaySnapshot);
  // busy 必须含「全自动收尾替换」：该事件先置 queueAutoReplacing，快照的 replacing 要等一次异步刷新，
  // 空窗里若只看 appStore.busy，路径设置与扫描按钮仍可点，会和写盘撞车。
  // 还要含 taskRunning：runTask 本身有在途互斥，但按钮不禁用的话，连点会先弹「任务进行中」错误框，
  // 且 catch 会误报「仍是上一份缓存」（第一次扫描其实还在跑）。
  const busy = $derived(writeBusy() || appStore.taskRunning);
  const browseMode = $derived(appStore.browseMode);
  // 名单来源 Tab：只切换「当前文件」行的输入与动作，不自动扫描（扫描仍由右侧按钮显式触发）。
  // 存在全局 store：切工作台组件销毁重挂后，仍停在用户上次选择的来源。
  const source = $derived(appStore.rosterSourceTab);
  // 完整时按命中的标准号给出中文标注（目录总数来自标准的 FolderList，用户可配置）
  const completeLabel = $derived(
    integrity?.standard === 1
      ? t.setup.tpl1Complete
      : integrity && integrity.standard >= 2
        ? t.setup.tplComplete(integrity.standard, integrity.expectedTotal)
        : "",
  );

  /** 缺失目录可能较多（标准三 126 条清单等），提示只列前几项，避免把确认框和状态行撑爆。
   *  标准四按反向校验只列缺失的一级骨架（≤11 项），这段截断对它自然退化为全列。 */
  function summarizeDirs(dirs: string[]): string {
    const max = 8;
    return dirs.length <= max ? dirs.join(", ") : `${dirs.slice(0, max).join(", ")} …`;
  }

  // FM 状态点已随 .fm 控件简化为单按钮而移除：扫描结果统一由名单预览与就绪胶囊呈现。

  // 当前组一变就清掉上一次检查结论：effect 只读 snap.currentGroup，
  // 切档后组名相同则结论保留（组名是这里能看到的唯一变更信号）
  let lastGroup = "";
  $effect(() => {
    const g = snap?.currentGroup ?? "";
    if (g !== lastGroup) {
      lastGroup = g;
      integrity = null;
    }
  });

  /** 浏览并选择 RTF：open 返回选中路径或 null（取消） */
  async function browseRtf() {
    const file = await open({
      filters: [{ name: "RTF", extensions: ["rtf"] }],
      title: t.setup.selectRtfDialogTitle,
    });
    if (typeof file === "string") {
      try {
        await applySnapshot(await api.setCurrentRtf(file));
        integrity = null;
      } catch (e) {
        await showError(e);
      }
    }
  }

  /** 浏览并选择 .fm 存档：只写入组配置，扫描由「扫描存档」显式触发（切换来源不自动扫描） */
  async function browseFm() {
    const file = await open({
      filters: [{ name: "FM", extensions: ["fm"] }],
      title: t.setup.selectFmDialogTitle,
    });
    if (typeof file !== "string") return; // 用户取消
    try {
      await applySnapshot(await api.setCurrentFm(file));
    } catch (e) {
      await showError(e);
    }
  }

  /** 扫描失败：若此前已有缓存，就把「还是上一份」说清楚（否则弹窗之外没有任何线索）。
   *  没有旧缓存时保持沉默 —— 错误弹窗本身已说明一切。 */
  function noteScanFailure() {
    const src = appStore.rosterSource;
    if (!src) {
      scanFail = null;
      return;
    }
    const label =
      src.kind === "fm"
        ? t.setup.sourceLabelFm
        : src.kind === "memory"
          ? t.setup.sourceLabelMemory
          : t.setup.sourceLabelRtf;
    scanFail = t.setup.scanFailedKeep(label, appStore.lastRtfScan?.total ?? 0);
  }

  /** 「运行中游戏」：读正在运行的 FM 进程内存，刷新球员/职员缓存（与 .fm 路线同一份缓存） */
  async function scanMemory() {
    scanFail = null;
    try {
      const scan = await runTask(t.setup.readMemoryBtn, () => api.scanFmMemory());
      // 内存路线没有文件路径：来源标记的 path 留空（只用于回显来源，不参与任何判定）。
      markRosterFilled(scan, { kind: "memory", path: "" });
      appStore.rtfPreview = "table"; // 切到名单 Tab，让用户立刻看到读到的名单
    } catch (e) {
      noteScanFailure();
      await showError(e);
    }
  }

  /** 「扫描存档」：解析已选中的 .fm 存档，刷新球员/职员缓存（与 RTF / 内存路线同一份缓存） */
  async function scanFm() {
    if (!snap?.currentFm) return; // 未选存档：按钮已禁用，这里只做防御
    const fmPath = snap.currentFm; // 取到局部变量：闭包里 TS 的判空收窄会失效
    scanFail = null;
    try {
      const scan = await runTask(t.setup.scanFmBtn, () => api.scanFm());
      markRosterFilled(scan, { kind: "fm", path: fmPath }); // 名单缓存已填充：触发名单预览重载
      appStore.rtfPreview = "table"; // 切到名单 Tab（两工作台共享：替换台也直接看到这份名单）
    } catch (e) {
      noteScanFailure();
      await showError(e);
    }
  }

  /** 检查完整性：按规则 json 的 FolderList 识别头像包归属哪个标准（用户改坏 json 会报错） */
  async function checkIntegrity() {
    if (!snap?.currentGroup) return;
    // 先取出目录到局部变量：闭包里 TS 的判空收窄会失效，且 runTask 包的正是这条命令
    const imgDir = snap.currentGroup;
    try {
      // runTask(任务名, 命令)：命令执行期间由底部状态栏接管进度条（后端 task:progress 事件实时驱动），
      // 传任务名让状态栏在第一条事件到达前就显示正确的名字，不残留上一个任务
      const got = await runTask(t.setup.checkIntegrityBtn, () => api.checkIntegrity(imgDir));
      // 【为什么要比对 currentGroup】检查一个 28 目录的大包要好几秒，期间用户可能已经换成另一个
      // 头像包：那份结论属于旧包，据此点「创建缺失目录」会在新包里凭空建出旧包的目录，
      // 还会把新包报成「完整」
      if (snap?.currentGroup !== imgDir) return;
      integrity = got;
      void refreshPackProbe(); // 检查结论同步给顶栏胶囊（否则要等下次切组才变色）
    } catch (e) {
      if (snap?.currentGroup !== imgDir) return; // 已经换包：这条错误不再打扰用户
      // 检查失败不能保留上一次的结论：否则卡片仍显示旧的「完整」绿胶囊，与「状态未知」的事实相反。
      integrity = null;
      await showError(e);
    }
  }

  /** [读取快照]（头像包 / 存档两行 config.xml 共用）：解析传入的 XML 并在快照预览中展示 */
  async function readXml(xmlPath: string) {
    if (!xmlPath) return;
    // 捕获发起时的作用域：大快照解析期间用户可能切档/切组，旧结果不能把「已读」记到新档头上
    // （与 checkIntegrity 的路径比对同一套护栏）。
    const profile = snap?.currentProfile;
    const group = snap?.currentGroup;
    const stale = () => {
      const now = appStore.displaySnapshot;
      return now?.currentProfile !== profile || now?.currentGroup !== group;
    };
    try {
      await runTask(t.setup.viewConfigBtn, () => api.readSnapshot(xmlPath));
      if (stale()) return; // 作用域已变：不标记已读、不切 Tab
      markSnapshotRead(xmlPath); // 记已读路径 + 触发快照预览重载（标记单点见 store，与替换收尾共用）
      appStore.rtfPreview = "snapshot"; // 切到快照 Tab（两工作台共享：替换台也同步看到）
    } catch (e) {
      if (stale()) return; // 已经换档/换组：这条错误不再打扰用户
      await showError(e);
    }
  }

  /** [打开文件]（头像包 / 存档两行 config.xml 共用）：打开传入 XML 所在目录 */
  async function openXmlDir(xmlPath: string) {
    if (!xmlPath) return;
    try {
      await api.openSnapshotDir(xmlPath);
    } catch (e) {
      await showError(e);
    }
  }

  /** 扫描头像：建图片索引缓存（供替换复用），结果已在后端写入日志面板 */
  async function scanImages() {
    if (!snap?.currentGroup) return;
    try {
      await runTask(t.setup.scanImagesBtn, () => api.scanImages());
    } catch (e) {
      await showError(e);
    }
  }

  /** 扫描RTF：解析当前 RTF 填充名单预览缓存，摘要存入全局态供「随机人」筛选 */
  async function scanRtf() {
    if (!snap?.currentRtf) return;
    const rtfPath = snap.currentRtf; // 取到局部变量：闭包里 TS 的判空收窄会失效
    scanFail = null;
    try {
      const scan = await runTask(t.setup.scanRtfBtn, () => api.scanRtf());
      markRosterFilled(scan, { kind: "rtf", path: rtfPath }); // 名单缓存已填充：rosterVersion 触发名单预览重载（标记单点见 store，与替换收尾共用）
      appStore.rtfPreview = "table"; // 切到名单 Tab（两工作台共享：替换台也直接看到这份名单）
    } catch (e) {
      noteScanFailure();
      await showError(e);
    }
  }

  /** 一键创建缺失目录（先弹确认），创建成功后重新检查拿最新结论 */
  async function fixMissing() {
    if (!snap?.currentGroup || !integrity || integrity.missing.length === 0) return;
    const ok = await ask(
      t.setup.missingDirsConfirm(integrity.standard, integrity.missing.length, summarizeDirs(integrity.missing)),
      { title: t.setup.missingDirsTitle },
    );
    if (!ok) return;
    // 取到局部变量：闭包里 TS 的判空收窄会失效
    const imgDir = snap.currentGroup;
    try {
      await api.createMissingDirs(imgDir, integrity.missing);
      // 复检和「检查完整性」按钮是同一条命令，同样经 runTask 让状态栏接管进度：
      // 不包的话后端照样发 task:progress，进度条会动而状态文字停在「就绪」
      const got = await runTask(t.setup.checkIntegrityBtn, () => api.checkIntegrity(imgDir));
      if (snap?.currentGroup !== imgDir) return; // 复检期间换包：旧包结论不能写到新包
      integrity = got;
      void refreshPackProbe(); // 补齐目录后顶栏胶囊立即重新判定
    } catch (e) {
      if (snap?.currentGroup !== imgDir) return; // 已经换包：旧包错误不再打扰用户
      await showError(e);
      // 创建可能「建了几个就失败」：后端在首个失败处早退，已建的目录留在磁盘上。
      // 复检一次即可让卡片显示「还缺哪些」，不必改后端返回结构。
      await checkIntegrity();
    }
  }
</script>

<!-- 两行 config.xml 共用同一组 [读取快照 | 打开文件] 按钮：
     按钮只认当行输入框里的路径——读取该 XML 的映射，或打开它所在的目录。
     头像包 live config.xml 与存档快照只是路径不同，不再各写一套按钮/处理函数 -->
{#snippet xmlRow(opts: {
  id: string;
  label: string;
  path: string;
  placeholder: string;
  exists: boolean;
  readTip: string;
  openTip: string;
})}
  <div class="path-row">
    <label for={opts.id}>{opts.label}</label>
    <div class="input-wrap">
      <Icon name="file" />
      <input
        id={opts.id}
        type="text"
        readonly
        value={opts.path}
        placeholder={opts.placeholder}
        use:tip={opts.path}
        use:pinScrollEnd={opts.path}
      />
    </div>
    <div class="path-actions">
      <button
        class="btn"
        onclick={() => readXml(opts.path)}
        disabled={busy || !opts.exists}
        use:tip={opts.exists ? opts.readTip : opts.placeholder}>{t.setup.viewConfigBtn}</button
      >
      <button
        class="btn"
        onclick={() => openXmlDir(opts.path)}
        disabled={busy || !opts.exists}
        use:tip={opts.exists ? opts.openTip : opts.placeholder}>{t.setup.openXmlBtn}</button
      >
    </div>
  </div>
{/snippet}

<!-- {#if snap}：快照未加载时不渲染整张卡片，避免读 snap.xxx 报错 -->
{#if snap}
  <div class="card setup-card">
    <div class="card-title">
      {t.setup.cardTitle} <span class="muted small">{snap.currentProfile}</span>
    </div>
    <!-- 头像包目录行：只读输入框 + [检查完整性 | 扫描头像] 按钮组；use:pinScrollEnd 把长路径钉到最右 -->
    <div class="path-row">
      <label for="sc-group">{t.setup.imgDirLabel}</label>
      <div class="input-wrap">
        <Icon name="folder" />
        <input
          id="sc-group"
          type="text"
          readonly
          value={snap.currentGroup ?? ""}
          placeholder={t.setup.imgDirPlaceholder}
          use:tip={snap.currentGroup ?? ""}
          use:pinScrollEnd={snap.currentGroup ?? ""}
        />
      </div>
      <div class="path-actions">
        <button
          class="btn"
          onclick={checkIntegrity}
          disabled={busy || !snap.currentGroup}
          use:tip={snap.currentGroup ? t.setup.checkIntegrityHint : t.setup.noGroupHint}
          >{t.setup.checkIntegrityBtn}</button
        >
        <button class="btn" onclick={scanImages} disabled={busy || browseMode || !snap.currentGroup} use:tip={browseMode ? t.setup.browseWriteHint : t.setup.scanImagesHint}
          >{t.setup.scanImagesBtn}</button
        >
      </div>
    </div>
    <!-- 头像包 config.xml 行：头像包根目录下 FM 实际读取的 live 映射文件；
         与下方「存档 config.xml」（本档本组的快照副本）是两份不同文件，标签必须区分 -->
    {@render xmlRow({
      id: "sc-pack-xml",
      label: t.setup.packXmlLabel,
      path: snap.packConfigXml?.path ?? "",
      placeholder: t.setup.packXmlPlaceholder,
      exists: !!snap.packConfigXml?.exists,
      readTip: t.setup.readPackXmlHint,
      openTip: t.setup.openPackXmlHint,
    })}
    <!-- 名单来源：分段按钮切换下方「当前文件」的输入路线（与替换台 [保留 | 覆写 | 生成] 同一分段控件样式）；
         切换只改变待扫描输入，不自动扫描 -->
    <div class="source-row">
      <span class="row-label">{t.setup.rosterSourceLabel}</span>
      <div class="seg3 source-seg" role="group" aria-label={t.setup.rosterSourceLabel}>
        <button
          class:active={source === "rtf"}
          aria-pressed={source === "rtf"}
          onclick={() => (appStore.rosterSourceTab = "rtf")}
          disabled={busy}>{t.setup.sourceRtf}</button
        >
        <button
          class:active={source === "fm"}
          aria-pressed={source === "fm"}
          onclick={() => (appStore.rosterSourceTab = "fm")}
          disabled={busy}>{t.setup.sourceFm}</button
        >
        <button
          class:active={source === "memory"}
          aria-pressed={source === "memory"}
          onclick={() => (appStore.rosterSourceTab = "memory")}
          disabled={busy}>{t.setup.sourceMemory}</button
        >
      </div>
    </div>
    <!-- 当前文件：路径随来源切换；内存路线没有文件路径，只保留「读取游戏」一个动作 -->
    <div class="path-row">
      <label for="sc-source-path">{t.setup.currentFileLabel}</label>
      {#if source === "memory"}
        <div class="input-wrap">
          <Icon name="file" />
          <input id="sc-source-path" type="text" readonly value={t.setup.memoryPathValue} />
        </div>
        <div class="path-actions">
          <button class="btn" onclick={scanMemory} disabled={busy || browseMode} use:tip={browseMode ? t.setup.browseWriteHint : t.setup.readMemoryHint}
            >{t.setup.readMemoryBtn}</button
          >
        </div>
      {:else if source === "fm"}
        <div class="input-wrap">
          <Icon name="file" />
          <input
            id="sc-source-path"
            type="text"
            readonly
            value={snap.currentFm || t.setup.fileUnsetValue}
            use:tip={snap.currentFm}
            use:pinScrollEnd={snap.currentFm}
          />
        </div>
        <div class="path-actions">
          <button
            class="btn"
            onclick={browseFm}
            disabled={busy || browseMode || !snap.currentGroup}
            use:tip={browseMode
              ? t.setup.selectFmBrowseHint
              : snap.currentGroup
                ? t.setup.selectFmHint
                : t.setup.noGroupHint}>{t.setup.selectFmBtn}</button
          >
          <button
            class="btn"
            onclick={scanFm}
            disabled={busy || browseMode || !snap.currentFm}
            use:tip={browseMode
              ? t.setup.browseWriteHint
              : snap.currentFm
                ? t.setup.scanFmHint
                : t.setup.selectFmFirstHint}>{t.setup.scanFmBtn}</button
          >
        </div>
      {:else}
        <div class="input-wrap">
          <Icon name="file" />
          <input
            id="sc-source-path"
            type="text"
            readonly
            value={snap.currentRtf || t.setup.fileUnsetValue}
            use:tip={snap.currentRtf}
            use:pinScrollEnd={snap.currentRtf}
          />
        </div>
        <div class="path-actions">
          <button
            class="btn"
            onclick={browseRtf}
            disabled={busy || browseMode || !snap.currentGroup}
            use:tip={browseMode
              ? t.setup.selectRtfBrowseHint
              : snap.currentGroup
                ? t.setup.selectRtfHint
                : t.setup.noGroupHint}>{t.setup.selectRtfBtn}</button
          >
          <button class="btn" onclick={scanRtf} disabled={busy || browseMode || !snap.currentRtf} use:tip={browseMode ? t.setup.browseWriteHint : t.setup.scanRtfHint}
            >{t.setup.scanRtfBtn}</button
          >
        </div>
      {/if}
    </div>
    <!-- 存档 config.xml 行：本档本组的存档快照（.user 下 config.xml 的副本），
         与头像包 live config.xml 共用同一组 [读取快照 | 打开文件] 按钮 -->
    {@render xmlRow({
      id: "sc-xml",
      label: t.setup.xmlLabel,
      path: snap.configXml?.path ?? "",
      placeholder: t.setup.xmlPlaceholder,
      exists: !!snap.configXml?.exists,
      readTip: t.setup.viewConfigHint,
      openTip: t.setup.viewSnapshotHint,
    })}
    <!-- 底部状态区：高度由卡内令牌锁死（--setup-status-h，26px）——
         无组引导 / 完整性结论都放在这里，且区内高度受限（单行省略、悬停看全文），
         不论出现哪条提示，本卡总高都不变（--task-min-h = 280），下层名单卡高度因此恒定。
         完整性结论行更高时由该区承载，卡片高度只在该临时状态下略增（名单卡下限见 --roster-min-h） -->
    <div class="setup-status">
      {#if scanFail}
        <!-- 扫描失败的显式告知优先于完整性结论：此刻用户最需要知道「名单没换」而不是包里缺目录 -->
        <p class="small statusline line-1 scan-fail" use:tip={scanFail}>{scanFail}</p>
      {:else if !snap.currentGroup}
        <p class="muted small statusline line-1" use:tip={t.setup.noGroupGuide}>{t.setup.noGroupGuide}</p>
      {:else if integrity !== null}
        {#if integrity.status === "complete"}
          <div class="statusline">
            <span class="pill ok"><span class="dot"></span>{completeLabel}</span>
            {#if integrity.extra.length > 0}
              <span class="note">{t.setup.extraDirsNote(integrity.extra.length)}</span>
            {/if}
          </div>
        {:else if integrity.status === "fixable"}
          <div class="statusline">
            <span class="pill warn"
              ><span class="dot"></span>
              {t.setup.pillMissingDirs(integrity.missing.length, integrity.found, integrity.expectedTotal)}
            </span>
            <button
              class="btn primary"
              onclick={fixMissing}
              disabled={busy || browseMode}
              use:tip={browseMode ? t.setup.browseWriteHint : undefined}
              >{t.setup.createMissingBtn}</button
            >
          </div>
          <p class="muted small sub-note">
            {t.setup.integrityFixable(
              integrity.standard,
              integrity.missing.length,
              integrity.found,
              integrity.expectedTotal,
              summarizeDirs(integrity.missing),
            )}
          </p>
        {:else}
          <div class="statusline">
            <span class="pill warn"><span class="dot"></span>{t.setup.pillUnknown}</span>
          </div>
          <p class="muted small sub-note">
            {t.setup.integrityUnknown}
          </p>
        {/if}
      {/if}
    </div>
  </div>
{/if}

<style>
  /* 本卡高度由 --task-min-h = 280 兜底，与替换台顶区同高。
       卡片统一 padding 12/18、内部统一 gap 6（段间距单点，子项不再带外边距）；
       不再为单行单独累加外边距，底部状态区仍锁 --setup-status-h（26px）。 */
  .setup-card {
    min-height: var(--task-min-h);
  }
  /* 路径行只保留列宽特化，纵向节奏走卡内 gap + margin */
  .path-row {
    grid-template-columns: 132px minmax(0, 1fr) auto;
  }
  /* 底部状态区：高度锁死为 --setup-status-h（26px）。
     无组引导 / 完整性结论都放在这里；引导提示强制单行省略（悬停看全文），
     提示出现或消失都不会改变本卡高度 */
  .setup-status {
    min-height: var(--setup-status-h);
    display: flex;
    align-items: center;
    gap: var(--sp-3);
    min-width: 0;
  }
  .line-1 {
    display: block; min-width: 0;
    white-space: nowrap; overflow: hidden; text-overflow: ellipsis;
  }
  /* 扫描失败行：用 warn 色与完整性胶囊同一语义，不与普通说明混色 */
  .scan-fail { color: var(--warn); }
  /* 完整性详情长句：贴在状态胶囊行下方的弱化说明（与 .statusline 的行距同档） */
  .sub-note {
    margin: 0;
  }
  /* 名单来源行：左标签 + 分段控件；控件宽度与替换台模式行同档。
     顶部一条分割线（border 1px + padding-top 2px）：落在头像包 config.xml 行下方 */
  .source-row {
    display: grid;
    grid-template-columns: 132px minmax(0, 1fr);
    align-items: center;
    gap: var(--sp-4);
    border-top: 1px solid var(--hairline);
    padding-top: 2px;
  }
  .source-row .row-label {
    text-align: right;
    color: var(--text-2);
  }
  .source-seg {
    justify-self: start;
    width: min(100%, 320px);
  }
</style>
