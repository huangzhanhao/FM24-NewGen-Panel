<!-- PlayerViewer · 单人预览/替换：搜索一名球员看其头像与资料，或选一张新图单独替换
     常驻替换台顶行（批量卡右侧并排），预览现场提升到 appStore.viewer，切工作台不丢预览。
     face 保持组件局部（绑定 blob 生命周期）；名单全量改由共享源 rosterStore 持有，
     与「名单预览」表读同一份数组（见 stores/roster.svelte.ts） -->
<script lang="ts">
  import { open, message } from "@tauri-apps/plugin-dialog";
  import { untrack } from "svelte";
  import { api } from "../../services/api";
  import { createAvatarBlobs } from "../../avatarBlobs.svelte";
  import { bytesToBlobUrl } from "../../services/images";
  import { showError } from "../../ui/dialog";
  import { t } from "../../text";
  import { appStore, basedValue, filterPlayers, refreshAfterMappingWrite, tip } from "../../stores/app.svelte";
  import { rosterStore, useRoster, useRosterError } from "../../stores/roster.svelte"; // 名单全量共享源
  import { ui } from "../../stores/ui.svelte";
  import { imageaiStore, setSourcePlayer } from "../../stores/imageai.svelte";
  import Icon from "../../ui/Icon.svelte";

  const FACE = "face"; // 单人只有一张图：加载器里的固定 key

  // 预览现场状态全部提升到 appStore.viewer（纯视图态），
  // 切工作台时组件虽然会被销毁，但 store 里的状态不会丢，重挂载后直接读回来。
  // 大对象/资源绑定（face blob 加载器）不进 store，保持组件局部（销毁时回收 blob URL）。
  const face = createAvatarBlobs(); // 本卡头像的 blob 账，回收由加载器代管

  // 组件重挂载时：store 里可能已有 preview（切工作台不丢），但 face 加载器是新建的空实例，
  // 需要根据 imagePath 重建 blob URL；imagePath 变化时（loadPreview 写入新预览）同样要刷新 blob。
  $effect(() => {
    const p = appStore.viewer.preview;
    if (p?.imagePath) void face.load({ [FACE]: p.imagePath });
    else void face.load({});
  });

  const snap = $derived(appStore.snapshot); // 当前快照：提供头像包目录作选图默认落点
  const busy = $derived(appStore.busy || imageaiStore.queueAutoReplacing); // 替换/自动替换写档中：写档按钮禁用
  // 浏览态（下拉选了别的档但没激活）：写只作用于激活档，这里必须禁用，否则会改到另一个档
  const browseMode = $derived(appStore.browseMode);
  /** 单人写盘在途：从点击到命令返回的这段时间里，预览目标必须冻结。 */
  let writing = $state(false);

  // ---- 选图后的二次确认 ---------------------------------------------------------------------------------------------
  /** 待确认的一次单人替换。选到文件的那一刻即冻结写入目标（uid + 姓名 + 档 + 组），与 AI 工作台
   *  「保存并替换」同一约定：弹窗期间无论预览怎么变，弹窗里核对的就是最终要写的那一个。 */
  type PendingReplace = {
    uid: string;
    /** 展示名：名单里的姓名，没有姓名时退回 UID */
    name: string;
    /** 所选图片的绝对路径（后端要求位于当前头像包内） */
    image: string;
    profile: string;
    group: string;
    /** 只对这一次写入生效的备份开关：初值取替换台总开关，可在弹窗里当场改 */
    backup: boolean;
  };
  let pending = $state<PendingReplace | null>(null);
  /** 所选新图的 blob URL（'' = 尚未就绪或已回收）。弹窗以它非空为打开条件：
   *  图片读完并解码后才赋值，弹窗一出现两张头像就都在，不会先空框后补图。 */
  let pickedUrl = $state("");
  /** 在用的新图 URL（回收用；不用 $state，避免被 effect 追踪）。 */
  let pickedLive = "";
  /** 本卡是否仍挂载：读图是异步的，读完时卡片可能已随切换工作台销毁，那时的 URL 要就地回收。 */
  let mounted = true;

  /** 换上新图 URL：先回收上一张。blob URL 不随 <img> 消失自动释放，反复选图会堆积。 */
  function setPickedUrl(url: string) {
    if (pickedLive) URL.revokeObjectURL(pickedLive);
    pickedLive = url;
    pickedUrl = url;
  }

  /** 结束确认流程并丢弃本次选图：没有写入时界面回到选图前的样子（卡片头像从未变过）。
   *  写盘在途不许调用（按钮禁用、Esc 与点遮罩都先判 writing）。 */
  function closePending() {
    pending = null;
    setPickedUrl("");
  }

  /** 卸载时回收新图 URL，并让仍在途的读图知道组件已不在。 */
  $effect(() => () => {
    mounted = false;
    setPickedUrl("");
  });

  /** 确认流程进行中（选到文件起算，含读图阶段）：卡片上会换人或写档的交互一律锁死。 */
  const confirming = $derived(pending !== null);
  /** 写档类按钮的统一禁用判据：写档中、单人写盘在途、确认流程中或浏览态。 */
  const writeBlocked = $derived(busy || writing || browseMode || confirming);
  /** 会改变「当前预览对象」的交互（搜索/上一个/下一个/选图）：写盘期间或确认流程中一律锁死。
   *  否则 A 的请求还在路上，用户翻到 B，成功提示与刷新就会指向 B（实际写的是 A）。 */
  const locked = $derived(busy || writing || confirming);

  /** Esc 关闭确认弹窗（与点遮罩、「取消」同口径：丢弃本次选图，不写档）；写盘在途时不响应。 */
  function onWindowKey(e: KeyboardEvent) {
    if (e.key === "Escape" && pending && !writing) closePending();
  }

  // 名单全量：由共享源唯一持有（与「名单预览」表读同一份数组，全局只有一份十几万行）。
  // 本卡不再自己拉流——换代（rosterVersion）由共享源自动重取，本卡只在搜索时读它。
  useRoster(); // 换代重取 + 卸载释放引用（引用计数，最后一个使用者离开才回收全量）
  useRosterError((e) => {
    // 取不到就留空，搜索退回按 UID 直查；但不能静默降级，否则用户分不清是读取失败还是真没这个人。
    appStore.viewer.matches = [];
    appStore.viewer.matchIdx = 0;
    void showError(e);
  });

  // 新名单落地：把命中的 UID 收窄到新名单里还在的那些（跨档后旧命中可能已不存在），
  // 而不是一律清空——用户重取期间刚搜过的结果不该无声消失。
  // 读 settledRows（最近一次完整落地的那份）而非渐进名单：重取期间它仍是旧代完整名单，
  // 相当于旧实现的「不提前清空旧名单」。
  $effect(() => {
    const rows = rosterStore.settledRows; // 订阅落地代数
    if (!rows) return;
    untrack(() => {
      if (appStore.viewer.matches.length === 0) return;
      const alive = new Set(rows.map((r) => r.uid));
      appStore.viewer.matches = appStore.viewer.matches.filter((u) => alive.has(u));
      if (appStore.viewer.matchIdx >= appStore.viewer.matches.length) appStore.viewer.matchIdx = 0;
    });
  });

  // 请求令牌：preview_player 是同步命令，缓存未命中时要重解析档景（15 万行、秒级），响应顺序不可控；
  // 将旧响应作废，只认最新请求，因为迟到的旧响应会把卡片盖回上一个球员，用户接着替换就会改错人。
  let previewToken = 0;

  /** 拉某名球员的预览，并把图片装载为 blob URL
   *  返回是否命中并刷新了卡片：true = 卡片已对齐本次请求；false = 空/被更新者作废/后端报错
   *  （报错时错误弹窗已在此处弹出）。调用方据此决定是否继续落笔，避免预览失败仍拿旧 UID 写档 */
  async function loadPreview(want: string): Promise<boolean> {
    const target = want.trim();
    if (!target) return false;
    const token = ++previewToken;
    try {
      const got = await api.previewPlayer(target);
      if (token !== previewToken) return false; // 已有更新的请求发出 → 这份结果整份作废
      appStore.viewer.preview = got;
      // 命中以数据源里的原始 UID 为准（名单资料优先于映射表）：输入不带 r- 前缀也能命中随机人；
      // 两者都空 = 没命中任何数据源，保持原样
      appStore.viewer.previewedUid = got?.record?.uid ?? got?.mapping?.uid ?? target;
      // face.load 由文件顶部的 $effect 统一负责（监听 preview.imagePath 变化）
      return true;
    } catch (e) {
      if (token !== previewToken) return false; // 迟到的失败同样不该覆盖新请求已经呈现的界面
      // 未命中（UID 无数据、名单里也没有）与后端报错同走统一错误弹窗，与批量替换失败一个反馈口径
      await showError(e);
      return false;
    }
  }

  /** 搜索：命中多条时在命中集合内前后切换；命中 0/1 条（按 UID / 唯一姓名直查是常态）时
   *  导航退化为整份名单——否则「上一个/下一个」会永远停在禁用态（旧实现只认多命中）。
   *  名单里找不到则退回按 UID 直查（未扫描名单时仍能预览映射），此时没有可导航的列表 */
  async function runSearch() {
    if (writing || confirming) return; // 写盘/确认期间目标已冻结：搜索会换人，直接拒绝（输入框也已禁用）
    const word = appStore.viewer.query.trim();
    if (!word) return;
    // 命中口径 = store 的 filterPlayers（与「名单预览」同一份实现）
    // 读完整落地的那份：拿半份名单搜会漏命中（渐进交付期间 settledRows 仍是上一代完整名单）
    const rows = rosterStore.settledRows ?? [];
    const hits = filterPlayers(rows, word);
    const target = hits.length ? hits[0].uid : word;
    // >1：只在命中集内翻（保留按国家/俱乐部筛出的子集语义）；≤1：用整份名单兜底导航
    const nav = hits.length > 1 ? hits.map((r) => r.uid) : rows.map((r) => r.uid);
    appStore.viewer.matches = nav;
    const at = nav.indexOf(target);
    appStore.viewer.matchIdx = at >= 0 ? at : 0;
    const ok = await loadPreview(target);
    // 预览落地后按数据源里的原始 UID 再对齐一次（输入不带 r- 前缀等归一化差异）
    if (ok) {
      const shown = nav.indexOf(appStore.viewer.previewedUid);
      if (shown >= 0) appStore.viewer.matchIdx = shown;
    }
  }

  /** 上一个/下一个：在导航列表（多命中集或整份名单）里前后移动（到头即禁用，不循环） */
  async function stepMatch(delta: number) {
    if (writing || confirming) return; // 同上：写盘/确认期间不允许换人
    const i = appStore.viewer.matchIdx + delta;
    if (i < 0 || i >= appStore.viewer.matches.length) return;
    appStore.viewer.matchIdx = i;
    await loadPreview(appStore.viewer.matches[i]);
  }

  /** 等一张图片真正解码完成；显示不了（文件损坏、不是图片）即拒绝。
   *  弹窗要在图片可显示之后才出现，解码不过的文件也在这一步就拦下，不进入确认。 */
  function whenDecoded(url: string, path: string): Promise<void> {
    return new Promise((resolve, reject) => {
      const probe = new Image();
      probe.onload = () => void probe.decode().then(resolve, reject);
      probe.onerror = () => reject(new Error(t.viewer.pickedUnreadable(path)));
      probe.src = url;
    });
  }

  /** 「选择替换的头像」= 选图 → 读图 → 二次确认 → 写档。确认之前不写任何东西。
   *  对话框默认落在当前头像包目录，从源头减少选到包外图片（后端 replace_single_face 拒包外路径）。
   *  取消文件对话框 → 不改任何状态；选到文件 → 冻结写入目标并读图，图能显示了才弹确认。 */
  async function browseAndReplace() {
    const target = appStore.viewer.previewedUid;
    if (!target || writing || pending) return; // 按钮已禁用，这里兜底
    const file = await open({
      filters: [{ name: t.viewer.imageFilterName, extensions: ["png", "jpg", "jpeg"] }],
      title: t.viewer.imageDialogTitle,
      defaultPath: snap?.currentGroup ?? undefined,
    });
    if (typeof file !== "string") return;
    if (!mounted || writing || pending) return; // 文件对话框期间状态不会被改动，仍按选图时的判据兜底一次
    // 【选到文件即冻结】uid/姓名/档/组在任何 await 之前取定：读图期间预览或作用域若变了，
    // 弹窗里核对的与实际写入的就会不是同一个人、不在同一个档。
    pending = {
      uid: target,
      name: rec?.name?.trim() || target,
      image: file,
      profile: snap?.currentProfile ?? "",
      group: snap?.currentGroup ?? "",
      backup: appStore.saveBackup, // 初值取全局开关，可在弹窗里当场改（只影响这一次）
    };
    try {
      const url = bytesToBlobUrl(file, await api.readImage(file));
      await whenDecoded(url, file);
      // 读完时卡片已销毁、或本次选图已被取消：这张图不再有人显示，就地回收
      if (!mounted || pending?.image !== file) {
        URL.revokeObjectURL(url);
        return;
      }
      setPickedUrl(url); // 到这里图已可显示：赋值即弹窗
    } catch (e) {
      closePending(); // 读不出、显示不了的图不进确认；下次选图重新来
      await showError(e);
    }
  }

  /** 执行单人替换：只使用确认弹窗里冻结的那一份（目标 uid、图片、档/组、备份开关），不读实时预览态。
   *  【为什么必须冻结】后端要读整档 XML，是秒级的；期间预览若变了，
   *  「写的是谁 / 提示里说谁 / 刷新谁」三处会指向不同的人。冻结后三处都只认这份快照。
   *  返回 true = 本次写入已有定论（已替换 / 未命中），确认弹窗随之关闭；
   *  false = 后端报错，弹窗保留，用户看完报错后可直接重试或取消，不必重新选图。 */
  async function replaceIt(p: PendingReplace): Promise<boolean> {
    try {
      // 档/组随请求带给后端，在写锁内比对——弹窗打开后作用域若变了，这次写入会被拒绝而不是写错档。
      const hit = await api.replaceSingleFace(p.uid, p.image, p.backup, p.profile, p.group);
      // hit=true 命中并替换；false 表示 config.xml 里本来就没这个 UID，未做修改
      // 这张图已作为写入目标发出：记下它，悬停「选择替换的头像」可回看「上一次写入的图」
      appStore.viewer.imgPathInput = p.image;
      // 先刷新再弹窗：message 是模态，resolve 于用户点「确定」，放在它后面会让界面在整个弹窗期间停在旧映射
      if (hit) await refreshAfterMappingWrite();
      await message(hit ? t.viewer.replacedOk(p.uid) : t.viewer.mappingNotFound(p.uid), {
        title: hit ? t.dialog.info : t.dialog.warning,
      });
      // 只刷新仍停在这一张的卡片：用户若已翻到别人，不把他拽回来
      if (appStore.viewer.previewedUid === p.uid) await loadPreview(p.uid);
      return true;
    } catch (e) {
      await showError(e);
      return false;
    }
  }

  /** 确认替换：弹窗里的「确认替换」。写盘期间弹窗保持打开（两枚按钮禁用），有定论后才关。 */
  async function confirmReplace() {
    const p = pending;
    if (!p || writing) return;
    writing = true;
    let settled = false;
    try {
      settled = await replaceIt(p);
    } finally {
      writing = false;
    }
    if (settled) closePending();
  }

  /** 还原替换：沿「本档本组快照备份链」往回退——点一次退一步。
   *  第 1 次取最新的备份（并把「点还原之前」的状态压进备份栈），之后每点一次取更早的一份，
   *  退到最早一份时后端返回 null（未写盘），这里提示已无可还原。
   *  「上次退到哪」由后端会话游标记着，不靠「取最新备份」推断（那正是 A/B 循环 bug 的成因）。 */
  async function restoreIt() {
    const target = appStore.viewer.previewedUid;
    if (!target || writing || confirming) return;
    const profile = snap?.currentProfile ?? "";
    const group = snap?.currentGroup ?? "";
    writing = true;
    try {
      const record = await api.restoreSingleFace(target, appStore.saveBackup, profile, group);
      if (record === null) {
        await message(t.viewer.restoreNoMore(target), { title: t.dialog.info });
      } else {
        await refreshAfterMappingWrite();
        await message(t.viewer.restoredOk(target, record), { title: t.dialog.info });
        if (appStore.viewer.previewedUid === target) await loadPreview(target);
      }
    } catch (e) {
      // 无可还原历史 / 备份里的图已不在包内：都是后端给出明确文案的业务失败，直接弹原文
      await showError(e);
    } finally {
      writing = false;
    }
  }

  /** 重掷替换：按标准规则给当前预览的球员重新抽一张图（后端固定重抽语义，见 reset_single_face），
   *  用于撤销手动指定、回到规则抽图结果。与 imgPathInput 无关：不读也不清 */
  async function resetReplace() {
    const target = appStore.viewer.previewedUid;
    if (!target || writing || confirming) return;
    const profile = snap?.currentProfile ?? "";
    const group = snap?.currentGroup ?? "";
    writing = true;
    try {
      const hit = await api.resetSingleFace(target, appStore.saveBackup, profile, group);
      await message(hit ? t.viewer.resetOk(target) : t.viewer.mappingNotFound(target), {
        title: hit ? t.dialog.info : t.dialog.warning,
      });
      if (hit) await refreshAfterMappingWrite(); // 重掷同样改了映射：统一刷新快照预览与头像
      if (appStore.viewer.previewedUid === target) await loadPreview(target);
    } catch (e) {
      await showError(e);
    } finally {
      writing = false;
    }
  }

  // 球员记录简写（未预览时为 null，模板用 ?? '—' 兜底）
  const rec = $derived(appStore.viewer.preview?.record ?? null);

  // ---- 「AI作图」：把预览球员设为生图数据源 -------------------------------------------------------------------------
  // 当前预览的球员是否已是生图数据源（按钮文字/描边随之变化作为反馈）
  const isSource = $derived(!!appStore.viewer.previewedUid && imageaiStore.sourcePlayer?.uid === appStore.viewer.previewedUid);
  /** 把当前预览的球员设为生图数据源，并切到「AI 生成头像」工作台
   *  与名单预览行尾「去抽图」同一机制（见 PlayersTable.sendToGenerate）：
   *  只切工作台、不碰预览区 Tab（共享的 appStore.rtfPreview 保留）；表内页码/搜索随卸载回初始 */
  function useForGenerate() {
    if (!appStore.viewer.previewedUid) return;
    // 姓名取名单记录（仅命中映射表时没有姓名，退回 UID 展示）
    setSourcePlayer(appStore.viewer.previewedUid, rec?.name?.trim() || appStore.viewer.previewedUid);
    ui.workbench = "ai";
  }

  // 第 15 列口径单点见 appStore（isStaffRoster/basedLabel/basedValue）

  /** 一个信息胶囊：标签 + 值；accent=强调色（随机人），mono=等宽（映射路径），bold=加粗（名字） */
  type Capsule = {
    label: string;
    value: string;
    accent?: boolean;
    mono?: boolean;
    bold?: boolean;
  };

  // 五个基础字段标签：顺序与「名单预览」表头对齐（国籍、第二国籍、发长、发色、种族）
  // $derived：label 读 t.*，写成普通常量会在实例初始化时冻结语言快照。
  const BASE_FIELDS = $derived([
    { label: t.table.colNat, key: "primaryNat" },
    { label: t.table.col2ndNat, key: "secNat" },
    { label: t.table.colHair, key: "hairLength" },
    { label: t.table.colColor, key: "hairColor" },
    { label: t.table.colEth, key: "ethnicityCode" },
  ] as const);

  /** 基础五枚胶囊（Basic/Ext 名单都有）：值缺失时以 — 占位，保证基础名单也有胶囊可看 */
  const baseCapsules = $derived.by<Capsule[]>(() => {
    const r = appStore.viewer.preview?.record;
    if (!r) return [];
    return BASE_FIELDS.map((f) => ({
      label: f.label,
      value: r[f.key].trim() || "—",
    }));
  });

  /** 拓展字段，顺序对齐「名单预览」表头列序：肤色 / 随机人 / 性别 / 年龄 / 身高 / 俱乐部 /
   *  所在地(球员)或偏好工作(职员) / 能力 / 潜力 / R.C.A / 自定义列
   *  仅拓展名单有；空值字段跳过，随机人胶囊（是/否）保持青绿强调色 */
  const extCapsules = $derived.by<Capsule[]>(() => {
    const d = appStore.viewer.preview?.record?.detailed;
    if (!d) return [];
    const out: Capsule[] = [];
    const push = (label: string, value: string, opts: Partial<Capsule> = {}) => {
      const v = value.trim();
      if (v) out.push({ label, value: v, ...opts });
    };
    push(t.table.colSkin, d.skinCode);
    if (d.isNewgen.trim()) push(t.table.colNewgen, d.isNewgen, { accent: true });
    push(t.table.colGender, d.gender);
    push(t.table.colAge, d.age);
    push(t.table.colHeight, d.height);
    push(t.table.colClub, d.club);
    push(appStore.basedLabel, basedValue(d));
    push(t.table.colCa, d.ca);
    push(t.table.colPa, d.pa);
    push(t.table.colRca, d.rca);
    // 第 19 列起的用户自定义列：后端无表头名，按「自定义N」命名，空列跳过
    d.extraFields.forEach((v, i) => push(t.viewer.extraField(i + 1), v));
    return out;
  });

  // 当前映射（等宽胶囊；无映射时不渲染）
  const mappingCapsule = $derived.by<Capsule | null>(() => {
    const m = appStore.viewer.preview?.mapping;
    if (!m) return null;
    return {
      label: t.viewer.colMapping,
      value: `${m.ethnicity}\\${m.image}`,
      mono: true,
    };
  });

  /** 全部胶囊并成一个池子：UID 排首位（球员唯一标识，等宽），名字紧随其后（加粗），
     其余按 base→ext→mapping 顺序追加；分组边界在 320 窄栏下会留出成片空白，折行交给模板的 .meta-row */
  const capsules = $derived.by<Capsule[]>(() => {
    const out: Capsule[] = [];
    // UID 排最前：记录级 UID 优先，没有时退回映射表 UID；都没有则跳过
    const uidValue =
      appStore.viewer.preview?.record?.uid || appStore.viewer.preview?.mapping?.uid || "";
    if (uidValue) out.push({ label: t.table.colUid, value: uidValue, mono: true });
    // 名字胶囊紧随，用 bold 变体；名字缺失时退回 UID（映射表命中也能显示一个标识）
    const nameValue =
      appStore.viewer.preview?.record?.name?.trim() || appStore.viewer.preview?.mapping?.uid || "";
    if (nameValue) out.push({ label: t.table.colName, value: nameValue, bold: true });
    out.push(...baseCapsules, ...extCapsules);
    if (mappingCapsule) out.push(mappingCapsule);
    return out;
  });
</script>

<!-- 卡片外壳由本组件自带（与 ReplacePanel/SetupCard 同一模式）；.viewer-card 同时是窄栏
     容器查询的锚点（app.css 的 .viewer-card + @container 块），动模板别丢类名 -->
<div class="card viewer-card">
  <div class="card-title">{t.viewer.section}</div>
  <div class="player-card">
    <!-- 搜索框与头像预览同列等宽 -->
    <div class="pc-search">
      <div class="search">
        <Icon name="search" />
        <input
          type="search"
          bind:value={appStore.viewer.query}
          placeholder={t.table.searchPlaceholder}
          aria-label={t.table.searchPlaceholder}
          disabled={locked}
          onkeydown={(e) => e.key === "Enter" && runSearch()}
        />
      </div>
    </div>

    <!-- 控件列：搜索按钮与上一个/下一个同一行（导航贴按钮右），列宽不够时导航整组折到按钮下方 -->
    <div class="pc-controls">
      <button type="button" class="btn sm" onclick={runSearch} disabled={!appStore.viewer.query.trim() || locked} use:tip={t.viewer.hint}>
        <Icon name="search" size={14} />
        {t.viewer.searchBtn}
      </button>
      <div class="face-nav">
        <!-- 导航列表：多命中 = 命中集；0/1 命中 = 整份名单（见 runSearch），位置计数只在 >1 时出现 -->
        <button type="button" class="btn sm" onclick={() => stepMatch(-1)} disabled={locked || appStore.viewer.matchIdx <= 0}
          >{t.viewer.prevMatch}</button
        >
        {#if appStore.viewer.matches.length > 1}<span class="muted small">{appStore.viewer.matchIdx + 1}/{appStore.viewer.matches.length}</span>{/if}
        <button type="button" class="btn sm" onclick={() => stepMatch(1)} disabled={locked || appStore.viewer.matchIdx >= appStore.viewer.matches.length - 1}
          >{t.viewer.nextMatch}</button
        >
      </div>
    </div>

    <!-- 头像预览：搜索框正下方 -->
    <div class="pc-face">
      {#if face.urls[FACE]}
        <img src={face.urls[FACE]} alt={t.viewer.title} class="face" />
      {:else}
        <div class="face-empty">{t.viewer.noImage}</div>
      {/if}
    </div>

    <!-- 右列第二行：人员信息区（名字与属性胶囊同区） -->
    <div class="pc-side">
      <div class="player-info">
        <!-- 信息胶囊单池：.meta-row 的 flex-wrap 按容器宽度自动折行；名字排首位并加粗；空值显示 — 不坍缩 -->
        {#if capsules.length}
          <div class="meta-row">
            {#each capsules as c (c.label + c.value + c.bold)}
              <span class="meta" class:accent={c.accent} class:mono={c.mono} class:bold={c.bold}>
                {c.label} <b>{c.value}</b>
              </span>
            {/each}
          </div>
        {/if}
      </div>
    </div>

    <!-- 动作行：四枚按钮同一行（选择替换的头像 / 还原替换 / 重掷替换 / AI作图）。
         第一枚选完图先弹确认（新旧头像对照），确认后才落盘，因此它是本行唯一的主操作（btn primary） -->
    <div class="replace-actions">
      <!-- 选图 → 读图 → 二次确认 → 写档。写档前提都在：当前组存在、已预览球员、不在写盘/确认/浏览态；
           写完悬停可回看「上一次写入的图」 -->
      <button class="btn primary" onclick={browseAndReplace}
        disabled={!snap?.currentGroup || !appStore.viewer.previewedUid || writeBlocked}
        use:tip={appStore.viewer.imgPathInput || undefined}>{t.viewer.browseBtn}</button
      >
      <!-- 还原替换：沿本档本组快照备份链往回退一步（后端按会话游标取更早的一份备份） -->
      <button class="btn" onclick={restoreIt} disabled={!appStore.viewer.previewedUid || writeBlocked}
        use:tip={t.viewer.restoreTip}>{t.viewer.restoreBtn}</button
      >
      <button class="btn" onclick={resetReplace} disabled={!appStore.viewer.previewedUid || writeBlocked}>{t.viewer.resetBtn}</button>
      <!-- AI作图：把当前预览的球员设为生图数据源并切到 AI 生图工作台（与名单行尾入口同机制）；
           已是该数据源时按钮文字/描边变化作为反馈；悬停提示用全称说明 -->
      <button
        class="btn gen-src-btn"
        class:on={isSource}
        onclick={useForGenerate}
        disabled={!appStore.viewer.previewedUid || locked}
        use:tip={isSource ? t.gen.source.selected : t.gen.source.sendTitle(rec?.name?.trim() || appStore.viewer.previewedUid)}
        >{isSource ? t.gen.source.selected : t.gen.source.useForGen}</button
      >
    </div>
  </div>
</div>

<!-- 选图后的二次确认：并排对照当前头像与所选新图，点「确认替换」才写档。
     打开条件是「有待确认的替换」且「新图已读完并可显示」（pickedUrl 非空），所以弹窗一出现两张图都在。
     点遮罩空白处 / 「取消」/ Esc 均为取消（丢弃本次选图，不写档）；写盘在途时这些入口全部不响应。 -->
<svelte:window onkeydown={onWindowKey} />

{#if pending && pickedUrl}
  <div
    class="modal-overlay"
    role="presentation"
    onclick={(e) => {
      if (e.target === e.currentTarget && !writing) closePending();
    }}
  >
    <div class="modal narrow" role="dialog" aria-modal="true" aria-label={t.viewer.confirmTitle}>
      <div class="modal-title">{t.viewer.confirmTitle}</div>
      <div class="modal-body">
        <p class="confirm-target">{t.viewer.confirmTarget(pending.name, pending.uid)}</p>
        <!-- 新旧对照：两张头像沿用卡片头像的同一套几何（全局 .face / .face-empty） -->
        <div class="face-compare">
          <figure>
            {#if face.urls[FACE]}
              <img class="face" src={face.urls[FACE]} alt={t.viewer.currentFace} />
            {:else}
              <div class="face-empty">{t.viewer.noImage}</div>
            {/if}
            <figcaption>{t.viewer.currentFace}</figcaption>
          </figure>
          <span class="face-arrow"><Icon name="chevronRight" size={16} /></span>
          <figure>
            <img class="face" src={pickedUrl} alt={t.viewer.newFace} />
            <figcaption>{t.viewer.newFace}</figcaption>
          </figure>
        </div>
        <p class="picked-path mono" use:tip={pending.image}>{pending.image}</p>
        <!-- 备份开关只作用于这一次写入：默认跟随替换台的总开关，可当场改 -->
        <label class="switch confirm-backup">
          <input type="checkbox" bind:checked={pending.backup} disabled={writing} />
          <span class="track"></span>{t.viewer.confirmBackup}
        </label>
      </div>
      <div class="modal-foot">
        <button class="btn" onclick={closePending} disabled={writing}>{t.viewer.confirmCancel}</button>
        <button class="btn primary" onclick={() => void confirmReplace()} disabled={writing}>
          {writing ? t.viewer.confirmBusy : t.viewer.confirmBtn}
        </button>
      </div>
    </div>
  </div>
{/if}

<style>
  /* 只写弹窗内的排版：窄尺寸由 app.css 的 .modal.narrow 给，两张头像的几何复用全局 .face / .face-empty */
  .confirm-target {
    margin: 0 0 var(--sp-5);
    color: var(--text-1);
    font-size: var(--fs-md);
    word-break: break-all;
  }
  /* 新旧对照：窗口窄到放不下并排时整张折行，不压缩头像 */
  .face-compare {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: center;
    gap: var(--sp-5) var(--sp-6);
    margin-bottom: var(--sp-5);
  }
  .face-compare figure {
    margin: 0;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: var(--sp-3);
  }
  .face-compare figcaption {
    font-size: var(--fs-sm);
    color: var(--text-3);
  }
  .face-arrow { flex: none; color: var(--text-3); }
  .picked-path {
    margin: 0 0 var(--sp-5);
    font-size: var(--fs-sm);
    color: var(--text-2);
    word-break: break-all;
  }
  /* 弹窗正文是纵向 flex：开关按自身内容取宽，不被拉伸成整行 */
  .confirm-backup { align-self: flex-start; }
</style>
