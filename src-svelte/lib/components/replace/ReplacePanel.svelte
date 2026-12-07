<!-- ReplacePanel · 「批量替换」面板：选模式与选项、发起/取消替换、按钮内铺实时进度 -->
<script lang="ts">
  import { ask } from "@tauri-apps/plugin-dialog";
  import { api } from "../../services/api";
  import { showError } from "../../ui/dialog";
  import { t } from "../../text"; // 全局文案常量
  import { appStore, refreshSnapshot, runTask, tip } from "../../stores/app.svelte";
  import { writeBusy } from "../../stores/imageai.svelte"; // 写盘忙碌单点（含全自动收尾替换的空窗）
  import Icon from "../../ui/Icon.svelte";

  // 三个模式的取值/标签/说明单点在 text.ts 的 t.replace.modes 维护；
  // value 是发往后端的协议值，label 显示在模式按钮上，desc 显示在选中模式旁
  const modeDesc = $derived(
    t.replace.modes.find((m) => m.value === mode)?.desc ?? "",
  );

  // 三个表单选项与复选框双向绑定
  // saveBackup 存在 appStore：单人替换页读同一个开关，两条写档路径同口径
  let mode = $state<"Preserve" | "Overwrite" | "Generate">("Preserve");
  let allowDuplicates = $state(true);
  let filterNewgen = $state(true);

  // 名单读取来源已移到「存档资料」卡：替换只消费运行游戏读取 / 扫描.fm存档 / 扫描RTF 填好的缓存，
  // 本面板不再有来源开关，也不在发起时补扫。

  // 替换只作用于后端当前激活档（浏览态下禁用发起）
  const snap = $derived(appStore.snapshot);
  const busy = $derived(writeBusy());
  const browseMode = $derived(appStore.browseMode);
  const ready = $derived(appStore.replaceReady);
  const cacheReady = $derived(appStore.rosterCacheReady);

  /** 发起替换：兜底校验目录完整性 → 既有映射预检（必要时确认）→ 调后端 start_replace */
  async function startReplace() {
    if (!snap?.currentGroup) return;
    // 取到局部变量：闭包里 TS 的判空收窄会失效（runTask 包的正是一条闭包）
    const imgDir = snap.currentGroup;
    try {
      // 兜底校验：用户可能跳过配置卡的完整性检查，这里再查一次；
      // 标准归属由后端按规则 json 的 FolderList 判定，complete（含超集）→ 静默继续
      // 经 runTask 让状态栏显示「检查完整性」进度：这条命令同样会发 task:progress，
      // 平铺大包的顶层条目很多，用户点完「替换头像」正是最需要反馈的时刻
      const res = await runTask(t.setup.checkIntegrityBtn, () =>
        api.checkIntegrity(imgDir),
      );
      if (res.status === "fixable") {
        const ok = await ask(
          t.replace.missingDirsConfirm(res.standard, res.missing.length),
          { title: t.replace.missingDirsTitle },
        );
        if (!ok) return;
        await api.createMissingDirs(imgDir, res.missing);
      } else if (res.status === "unknown") {
        const ok = await ask(t.replace.unknownConfirm, {
          title: t.replace.unknownTitle,
        });
        if (!ok) return;
      } // complete（标准目录齐全，含多出未配置目录）→ 静默继续
      // 发起前预检：本次会不会把本档既有映射清空（只有「生成」+ 档景非空才要求确认）。
      // 点过确认的这一轮带 allowBlank 发起，流水线里那条写前拦截才会放行而不是中止——
      // 「就是要清空」由此有了应用内通路，不必再去手工删档景文件绕开守卫
      const pre = await runTask(t.replace.preflightTask, () =>
        api.preflightReplace(mode),
      );
      let allowBlank = false;
      if (pre.needsConfirm) {
        const ok = await ask(t.replace.blankConfirm(pre.existing), {
          title: t.replace.blankTitle,
        });
        if (!ok) return;
        allowBlank = true;
      }
      // 调后端启动替换（异步后台线程），随后刷新快照：replacing 变 true → 全局禁用
      await api.startReplace({
        mode,
        filterNewgen,
        allowDuplicates,
        saveBackup: appStore.saveBackup,
        allowBlank,
      });
      await refreshSnapshot(); // 不可丢：替换期间取消按钮可用、全局禁用生效
    } catch (e) {
      await showError(e);
    }
  }

  /** 请求取消替换：必须 await 并捕获失败——数万条替换进行中点取消若无声失败，
   *  界面毫无反馈，用户只会以为按钮坏了 */
  let cancelling = $state(false);
  async function cancelReplace() {
    if (cancelling) return; // 一次请求在途就不重发（失败弹一次窗就够，别叠一层）
    cancelling = true;
    try {
      await api.cancelReplace();
    } catch (e) {
      await showError(e);
    } finally {
      cancelling = false;
    }
  }
</script>

<div class="card">
  <div class="card-title">{t.replace.cardTitle}</div>
  <div class="field-row">
    <span class="row-label">{t.replace.modeLabel}</span>
    <div class="seg3" role="group" aria-label={t.replace.modeLabel}>
      {#each t.replace.modes as m}
        <button
          class:active={mode === m.value}
          aria-pressed={mode === m.value}
          onclick={() => (mode = m.value)}
          disabled={busy}>{m.label}</button
        >
      {/each}
    </div>
    <span class="field-note muted small">{modeDesc}</span>
  </div>
  <!-- 选项开关：底层仍是 input checkbox + bind:checked（键盘/读屏语义不变），外观由 .switch/.track 皮肤化 -->
  <div class="field-row">
    <span class="row-label">{t.replace.optionsLabel}</span>
    <div class="opt-line">
      <label class="switch">
        <input type="checkbox" bind:checked={allowDuplicates} disabled={busy} />
        <span class="track"></span>{t.replace.optAllowDuplicates}
      </label>
      <label class="switch">
        <input type="checkbox" bind:checked={filterNewgen} disabled={busy} />
        <span class="track"></span>{t.replace.optFilterNewgen}
      </label>
      <label class="switch">
        <input
          type="checkbox"
          bind:checked={appStore.saveBackup}
          disabled={busy}
        />
        <span class="track"></span>{t.replace.optSaveBackup}
      </label>
    </div>
  </div>
  <!-- 开始/取消按钮：未就绪或忙碌时禁用开始，非忙碌时禁用取消
       实时进度直接画在按钮里：底是禁用态中性灰，绿色填充层按百分比从左往右铺，100% 即整颗全绿；
       阶段文案与计数以底部状态栏为唯一出处，这里不重复 -->
  <div class="cta-row">
    <button
      class="btn primary"
      class:running={busy}
      onclick={startReplace}
      disabled={busy || appStore.taskRunning || browseMode || !ready}
      use:tip={browseMode
        ? t.replace.browseDisabledHint
        : !cacheReady
          ? t.replace.needRoster
          : ""}
    >
      <!-- 填充层：宽度绑定进度百分比；aria-hidden 避免被读屏当作内容 -->
      {#if busy}
        <span
          class="btn-fill"
          style="width:{appStore.progress.value}%"
          aria-hidden="true"
        ></span>
      {/if}
      <span class="btn-label">
        {#if !busy}
          <Icon name="play" size={14} />
        {/if}
        {busy ? `${t.replace.runningBtn} ${appStore.progress.value}%` : t.replace.startBtn}
      </span>
    </button>
    <button
      class="btn cancel"
      onclick={cancelReplace}
      disabled={!busy || cancelling}>{t.replace.cancelBtn}</button
    >
  </div>
</div>

<style>
  /* 本卡不再设容器查询：字段行改由 flex-wrap 自己决定谁换行——
     标签与分段控件同排，只有说明文字先掉行；不再有「一窄就整行竖排」的分支，
     视口/容器两套断点因此一并删除，少一处要同步的宽度阈值 */

  /* 字段行：标签与控件始终同排——标签 flex:none 不挤压、分段控件按内容取宽；
     只有说明文字（.field-note）的 flex-basis 最小，宽度不够时它先整段换到下一行。
     标签列不再固定 78px：短标签「模式：」不该白占分段控件 32 像素的横向预算。
     行距 row-gap 只在发生换行时占位，单排时不改变卡内节奏 */
  .field-row {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    column-gap: var(--sp-4);
    row-gap: var(--sp-2);
    min-width: 0;
  }
  .field-row .row-label {
    flex: none;
    white-space: nowrap;
    color: var(--text-2);
  }
  /* 分段控件按内容取宽；整行过窄时它自己换到下一行，不压扁三颗按钮 */
  .field-row .seg3 {
    flex: 0 1 auto;
    max-width: 100%;
  }
  /* 模式说明：flex-basis 取自身内容宽（auto）——行内放得下时跟在按钮组右侧，
     放不下就整段落到下一行（而不是被压成窄条、在按钮旁边卷成三行）。
     落行后由 flex-grow 占满整行，仍是一行；再窄才在行内折行 */
  .field-note {
    flex: 1 1 auto;
    min-width: 0;
  }
  /* 选项行：三个开关同一行（优先缩减边距而非折行）；实在放不下才 wrap 兜底 */
  .opt-line {
    flex: 1 1 auto;
    min-width: 0;
    display: flex;
    flex-wrap: wrap;
    gap: var(--sp-2) var(--sp-4);
  }
  .opt-line .switch { gap: var(--sp-2); }

  /* CTA 整行向下吸附：卡被顶行拉伸时，多余高度沉在「选项 ↔ 按钮」之间，
     使本卡主操作行与右侧单人卡的动作行齐平（app.css 的 .cta-row 里 margin-top:auto 承担）。
     取消按钮定宽 92px：宽度是本面板的局部排版需求，用消费处的局部类表达，
     不进全局按钮族（全局只保留尺寸与语义两类修饰符） */
  .cta-row .btn.cancel { width: 92px; }
</style>
