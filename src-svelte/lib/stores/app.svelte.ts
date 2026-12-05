/**
 * 全局应用状态与后端事件订阅：前端与后端交互的中枢。
 * appStore 集中持有后端快照与两条进度通道，派生 getter 单点维护核心业务规则，各组件只消费；
 * listen 订阅后端主动 emit 的事件（与命令 invoke 相反），initListeners 由 App 挂载时调用一次。
 */
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { api } from '../services/api';
import { t } from '../text';
import type { AppSnapshot, IntegrityResult, PlayerPreview, PlayerRecord, ProgressPayload, RtfScanResult, TaskProgressPayload } from '../types';
import { appendLogBatch, clearDisplay, filterLines, logStore, newerThanHistory, trimDisplay } from './log.svelte';

/** 替换流水线的最终结果（'' = 尚未发生过替换）。事件载荷不含 ''，lastResult 初始值用它。 */
export type ReplaceResult = 'finished' | 'cancelled' | 'failed' | '';

/** 全局应用状态（runes，响应式）。snapshot 由命令返回值整体替换。 */
export const appStore = $state({
  snapshot: null as AppSnapshot | null,        // 后端回传的全局快照（真实激活态；初始 null，启动后填充）
  profilePreview: null as AppSnapshot | null,  // 浏览态预览快照：下拉选档未点「激活」时的展示数据（null=无浏览态）
  selectedProfile: 'No Profile',               // 下拉选中的存档名；≠ snapshot.currentProfile 即处于浏览态
  /** 替换流水线进度通道：状态文字 + 百分比 + 阶段内「第 n 个 / 共 total 个」。
   *  与 task 同形状，StatusBar 才能用同一段计数渲染逻辑渲染两条通道。 */
  progress: { status: '', value: 0, current: 0, total: 0 } as ProgressPayload,
  /** 轻量任务（检查完整性/扫描头像/扫描RTF/读取快照）的进度通道，与替换的 progress 分开、互不干扰。
   *  生命周期由 runTask 管：点击时清空并置任务名，命令成功补 100%；「taskRunning=false 但 value>0」
   *  表示刚跑完，状态栏保留这条 100% 直到 scheduleBarClear 的 20 秒到点（或替换开始时清掉）。 */
  task: { status: '', value: 0, current: 0, total: 0 } as TaskProgressPayload,
  taskRunning: false,                          // 是否有轻量任务在跑：由 runTask 包住命令调用置位
  lastResult: '' as ReplaceResult,             // 最近一次替换结果
  saveBackup: true,                            // 「保存备份」开关：批量与单人替换共用，仅本会话内存活
  rosterVersion: 0,                            // 名单预览版本号：名单缓存填充/清空时 +1，触发 PlayersTable 重载
  /** 最近一次解析名单的摘要（null=手上没有名单）。来源：扫描RTF 成功、替换成功（随 replace:finished 回传）。
   *  名单预览/单人替换据此判断名单格式——拓展格式才有「随机人」筛选，extStaff 时第 15 列是偏好工作。 */
  lastRtfScan: null as RtfScanResult | null,
  rosterReady: false,                          // 后端名单缓存里有没有数据；名单预览据此决定是否渲染工具条
  /** 名单缓存的解析来源：kind 区分 RTF/.fm/游戏内存，path 是扫描当时的名单路径（内存路线为空）。
   *  来源只用于回显；替换消费现有缓存，不再按来源补扫。 */
  rosterSource: null as { kind: 'rtf' | 'fm' | 'memory'; path: string } | null,
  /** 存档资料台的名单来源选择（'rtf' | 'fm' | 'memory'）：只决定「当前文件」行展示哪份输入，
   *  不参与扫描/替换判定。存全局态：切工作台组件销毁重挂后仍保持上次选择。 */
  rosterSourceTab: 'rtf' as 'rtf' | 'fm' | 'memory',
  /** 名单预览的视图过滤：'all' 全部 / 'player' 仅球员 / 'staff' 仅职员。
   *  纯前端视图态：切换只重算过滤，不触发重取、不作废 rosterReady；换代复位见 resetRosterView。 */
  rosterView: 'all' as 'all' | 'player' | 'staff',
  /** 预览区当前 Tab（'table'=名单预览 / 'snapshot'=快照预览）。存档资料台与替换台共用同一份：
   *  在存档台「读取快照」后翻到快照 Tab，切到替换台仍停在快照 Tab（两处状态一致，2026-09-30 用户拍板）。 */
  rtfPreview: 'table' as 'table' | 'snapshot',
  /** 最近一次「读取快照」的快照文件路径（null=尚未读过）。快照预览只认这份：与它一致才拉数据，
   *  切档/切组后自动回引导空态（清零见 applySnapshot）。 */
  snapshotReadPath: null as string | null,
  snapshotVersion: 0,                          // 快照预览版本号：读取快照成功或替换成功后 +1，触发快照预览重载（同路径重读也生效）
  /** 当前组的头像包探活结论（就绪胶囊用；null=探测中/未探测）。只认 group 与当前组一致的结论，
   *  避免切组瞬间拿旧包结论把状态点刷绿。 */
  packProbe: null as IntegrityResult | null,
  packProbeGroup: '',                          // packProbe 对应的头像包目录（与 currentGroup 一致才算数）
  packProbing: false,                          // 探测在途：期间胶囊保持橙色（未确认即未就绪）

  /** 单人替换卡（PlayerViewer）的预览现场。
   *  纯视图态集中在这里，组件重挂载时直接读回来；切工作台不销毁、不丢预览。
   *  roster / face（blob 加载器）不纳入：前者由 rosterVersion 驱动在组件内重取，
   *  后者必须跟组件生命周期绑定（销毁时回收 blob URL）。 */
  viewer: {
    query: '',                                  // 搜索框内容
    preview: null as PlayerPreview | null,      // 最近一次预览的后端返回
    previewedUid: '',                           // 当前显示球员的 UID（'' = 还没预览过）
    imgPathInput: '',                           // 用户选的替换图片路径
    matches: [] as string[],                    // 搜索命中的 UID 列表
    matchIdx: 0,                                // matches 里当前停靠的位置
  },

  /** 名单预览（PlayersTable）的视图态，供两个工作台的 RosterSnapshotTabs 共用。
   *  PagedResource 实例是组件本地新建的（切工作台时销毁），但其内部 state 在这里持久化；
   *  组件构造后通过 $effect 从这里恢复 page/search/sort/newgen 等状态。
   *  rosterVersion 换代时，PagedResource 构造 effect 会自动复位，这些值也随之作废。 */
  rosterViewState: {
    page: 0,                              // PagedResource.page（0 起）
    search: '',                           // PagedResource.search（已生效）
    searchDraft: '',                      // PagedResource.searchDraft（输入框草稿）
    sortKey: null as string | null,       // PlayersTable.sortKey
    sortDesc: false,                      // PlayersTable.sortDesc
    newgenFilter: 'any' as 'any' | 'yes' | 'no',
    extCols: true,                        // 拓展列展开态（两个工作台统一：存档台/替换台都默认展开）
  },

  /** 快照预览（SnapshotPreview）的视图态，两个工作台共用。 */
  snapshotViewState: {
    page: 0,
    search: '',
    searchDraft: '',
    newgenFilter: 'any' as 'any' | 'yes' | 'no',
  },

  // ---- 展示态派生 getter（核心业务规则单点维护，各组件只消费） ------------------------------------------------------
  /** 展示用快照：浏览态优先，否则真实激活快照。侧栏/当前任务卡/快照预览等展示类组件统一用它。 */
  get displaySnapshot(): AppSnapshot | null {
    return this.profilePreview ?? this.snapshot;
  },
  /** 是否有替换在进行：replacing 是后端全局运行标志，读激活快照即可；各组件统一用它禁用按钮。 */
  get busy(): boolean {
    return !!this.snapshot?.replacing;
  },
  /** 浏览态：下拉选中的存档 ≠ 后端激活档（尚未激活）。展示只读、写激活档的操作应禁用。 */
  get browseMode(): boolean {
    const active = this.snapshot;
    return !!active && this.selectedProfile !== active.currentProfile;
  },
  /** 球员/职员缓存是否可用：后端快照条数或本次会话扫描结果任一证明「非空」。
   *  扫描成功时 markRosterFilled 只改本地标记、不重拉快照，所以两个口径缺一不可。 */
  get rosterCacheReady(): boolean {
    const s = this.snapshot;
    if ((s?.rosterCount ?? 0) > 0) return true;
    return this.rosterReady && (this.lastRtfScan?.total ?? 0) > 0;
  },
  /** 头像包是否合法：当前组已完成探活且结论为 complete。探活不覆盖「可修复/无法识别」——
   *  那两种状态下头像包不能直接开工，胶囊保持橙色。 */
  get packReady(): boolean {
    const s = this.snapshot;
    return (
      !this.packProbing &&
      !!s?.currentGroup &&
      this.packProbeGroup === s.currentGroup &&
      this.packProbe?.status === 'complete'
    );
  },
  /** 存档资料台就绪：激活档 + 已选头像包 + 头像包合法（探活 complete）+ 名单缓存合法且非空。
   *  单点定义在 store 里，既给顶栏胶囊判定，也能被单元测试直接覆盖。 */
  get archiveReady(): boolean {
    const s = this.snapshot;
    return (
      !!s &&
      s.currentProfile !== 'No Profile' &&
      !!s.currentGroup &&
      this.packReady &&
      this.rosterCacheReady
    );
  },
  /** 替换就绪：激活档 + 已选头像包 + 球员/职员缓存非空（替换的唯一输入是缓存）。 */
  get replaceReady(): boolean {
    const s = this.snapshot;
    return !!s && s.currentProfile !== 'No Profile' && !!s.currentGroup && this.rosterCacheReady;
  },
  /** 替换台顶部的缺失项清单：未选 Profile / 未选组 / 名单缓存为空，缺哪条列哪条文案。
   *  与 replaceReady 同一套条件（数组非空 ⇔ 未就绪），单点维护免得两处口径漂移。 */
  get missingPrerequisites(): string[] {
    const s = this.snapshot;
    return [
      !s || s.currentProfile === 'No Profile' ? t.replace.needProfile : '',
      s && !s.currentGroup ? t.replace.needGroup : '',
      s && !this.rosterCacheReady ? t.replace.needRoster : '',
    ].filter(Boolean);
  },
  /** 第 15 列语义单点：extStaff（拓展职员）名单的「所在地」列实为「偏好工作」。
   *  按后端协议码 formatCode 判，不依赖中文展示文案（展示文案可变，各消费点各 $derived 一份会漂移）。 */
  get isStaffRoster(): boolean {
    return this.lastRtfScan?.formatCode === 'extStaff';
  },
  /** 第 15 列表头文案：职员名单「偏好工作」，球员名单「所在地」。 */
  get basedLabel(): string {
    return this.isStaffRoster ? t.table.colJob : t.table.colBased;
  },
});

/** 第 15 列取值：球员读 based，职员读 preferredJob（另一个在解析侧恒为空串）。 */
export function basedValue(detailed: PlayerRecord['detailed'] | null): string {
  return (appStore.isStaffRoster ? detailed?.preferredJob : detailed?.based) ?? '';
}

/** 人员分组（kind 的行级派生）：staffMale/staffFemale 归「职员」，其余归「球员」。
 *  判据是 types.ts 的 PersonKind 协议值，不从可空的拓展字段反推。 */
export function personKindGroup(r: PlayerRecord): 'player' | 'staff' {
  return r.kind === 'staffMale' || r.kind === 'staffFemale' ? 'staff' : 'player';
}

/** 判定列：该行的名单格式口径（不渲染成表格列），供混合名单下第 15 列逐行取值。 */
export function rowFormatOf(r: PlayerRecord): 'extPlayer' | 'extStaff' {
  return personKindGroup(r) === 'staff' ? 'extStaff' : 'extPlayer';
}

/** 名单视图复位为「全部」（名单预览 onReset 调用，与 newgenFilter 复位同款口径）。 */
export function resetRosterView() {
  appStore.rosterView = 'all';
}

/** 搜索用的小写拼接串缓存：PlayerRecord 是后端名单快照，UI 从不原地修改其字段，
 *  故按对象身份缓存一次即可（换代后旧记录被整份丢弃，WeakMap 随之回收）。 */
const searchTextCache = new WeakMap<PlayerRecord, string>();

/** 一行的搜索正文：UID、姓名、国籍、俱乐部拼成一份小写串。
 *  【为什么拼接】逐字段 toLowerCase 是每行 4 次字符串分配；大名单（十几万行）上这是搜索的主要开销。
 *  分隔符用 \u0000（键盘输入不了），避免「UID 尾部 + 姓名开头」拼出跨字段的假命中。 */
function searchText(r: PlayerRecord): string {
  let s = searchTextCache.get(r);
  if (s === undefined) {
    s = `${r.uid}\u0000${r.name}\u0000${r.primaryNat}\u0000${r.detailed?.club ?? ''}`.toLowerCase();
    searchTextCache.set(r, s);
  }
  return s;
}

/** 名单搜索口径（名单预览表格 / 单人替换卡共用这一份实现）：
 *  UID、姓名、国籍、俱乐部任一包含搜索词即命中，大小写不敏感；
 *  俱乐部只有拓展名单有（基础名单为空串，不参与匹配）；搜索词为空视为全部命中。 */
export function matchPlayer(r: PlayerRecord, word: string): boolean {
  const w = word.trim().toLowerCase();
  return !w || searchText(r).includes(w);
}

/** 过滤出命中的记录（保持入参顺序）；搜索词为空时原样返回。
 *  搜索词只在入口归一化一次（旧实现把它放进逐行匹配里，等于每行重新 trim+toLowerCase）。 */
export function filterPlayers(rows: readonly PlayerRecord[], word: string): PlayerRecord[] {
  const w = word.trim().toLowerCase();
  if (!w) return [...rows];
  return rows.filter((r) => searchText(r).includes(w));
}

/** 悬停提示：样式见 app.css 的 .tip（虚线描边 + 页面底色）。文本为空/缺省不挂载。
 *  用自绘气泡替代原生 title 的理由：原生气泡不跟随主题、不能换行排版，也跟不上滚动。
 *  挂载时删掉 node 上的原生 title——两套提示同时出现会读成两条互相矛盾的信息。 */
export function tip(node: HTMLElement, text?: string | null) {
  /** 视口边距（px）：气泡不许贴边，离屏幕边缘至少留这么宽。 */
  const EDGE = 8;
  /** 与元素的间距（px）。 */
  const GAP = 6;
  let bubble: HTMLDivElement | null = null;

  /** 落位：默认贴元素下方左对齐；下方空间不够翻到上方；左右夹取到视口内。 */
  function place(el: HTMLDivElement) {
    const host = node.getBoundingClientRect();
    const box = el.getBoundingClientRect();
    let top = host.bottom + GAP;
    if (top + box.height > window.innerHeight - EDGE) {
      const above = host.top - GAP - box.height;
      top = above >= EDGE ? above : Math.max(EDGE, window.innerHeight - EDGE - box.height);
    }
    const maxLeft = window.innerWidth - EDGE - box.width;
    const left = Math.min(Math.max(EDGE, host.left), Math.max(EDGE, maxLeft));
    el.style.top = `${Math.round(top)}px`;
    el.style.left = `${Math.round(left)}px`;
  }

  function hide() {
    if (!bubble) return;
    bubble.remove();
    bubble = null;
  }

  function show() {
    if (!text?.trim() || bubble) return;
    const el = document.createElement('div');
    el.className = 'tip';
    el.textContent = text;
    document.body.appendChild(el);
    place(el); // 先量后落位：插入后同一帧内量得到尺寸，不会先闪在默认位置
    bubble = el;
  }

  // 滚动（capture，能收到任意内层滚动容器的）与窗口失焦都要收起：气泡是 fixed 定位，
  // 不会跟着元素走，留着就脱锚指错了地方。
  function onScroll() {
    hide();
  }

  node.removeAttribute('title');
  node.addEventListener('mouseenter', show);
  node.addEventListener('mouseleave', hide);
  node.addEventListener('blur', hide);
  window.addEventListener('scroll', onScroll, true);
  window.addEventListener('blur', hide);

  return {
    /** 文本变了：先收起再等下次悬停按新文本重建（不做原地改字，省一套重排逻辑）。 */
    update(next?: string | null) {
      text = next;
      hide();
    },
    destroy() {
      hide();
      node.removeEventListener('mouseenter', show);
      node.removeEventListener('mouseleave', hide);
      node.removeEventListener('blur', hide);
      window.removeEventListener('scroll', onScroll, true);
      window.removeEventListener('blur', hide);
    },
  };
}

/** 作用域变更钩子：切档/切组/换名单时通知其它 store 作废与作用域绑定的状态。
 *  用注册表而不是直接 import imageai store —— app 是被依赖方，反向 import 会成环。 */
const scopeResetHooks = new Set<() => void>();

/** 注册「作用域变更」回调，返回注销函数（目前只有 imageai store 注册一次，进程级不过期）。 */
export function onScopeReset(hook: () => void): () => void {
  scopeResetHooks.add(hook);
  return () => scopeResetHooks.delete(hook);
}

/** 快照代次：任何一次「更新的一次落地」都会 +1，在途的 get_app_state 据此丢弃。
 *  典型竞态：启动/替换收尾/自动替换收尾各触发一次 refreshSnapshot，先发的可能后返回。 */
let snapshotSeq = 0;

/** 主动拉一次最新快照（调后端 get_app_state）。旧响应不覆盖新状态（见 snapshotSeq）。 */
export async function refreshSnapshot() {
  const seq = ++snapshotSeq;
  const s = await api.getAppState();
  if (seq !== snapshotSeq) return; // 期间已有更新的一次落地/刷新：本次结果已过期
  adoptSnapshot(s);
}

/** 直接用命令返回的快照替换本地状态（省一次 get_app_state 往返）。
 *  【作用域变化要复位派生标记】切档/切组/换名单时后端会清空名单缓存但只回传快照，
 *  缓存作废只能靠这几个量比对出来；不复位，名单预览会继续显示上一个档/组的名单。 */
export async function applySnapshot(s: AppSnapshot) {
  snapshotSeq++; // 命令返回值是权威结果：作废所有在途 get_app_state
  adoptSnapshot(s);
}

/** 落地一份快照（唯一写入口）。调用方负责先作废在途请求。 */
function adoptSnapshot(s: AppSnapshot) {
  const prev = appStore.snapshot;
  const scopeChanged =
    !!prev &&
    (prev.currentProfile !== s.currentProfile ||
      prev.currentGroup !== s.currentGroup ||
      prev.currentRtf !== s.currentRtf);
  if (scopeChanged && prev) {
    appStore.rosterReady = false; // 后端名单缓存已作废 → 名单预览回引导空态
    appStore.lastRtfScan = null;  // 摘要「是这份名单解析出来的」，名单换了就作废
    appStore.rosterSource = null; // 来源随摘要一起作废，留着会让状态点认成「当前 .fm 已扫描」
    appStore.rosterVersion++;     // 触发名单预览按清空后的空态重画
    // 快照读态跟「档+组」走、不跟 RTF 走（快照文件是档+组的 config.xml 副本，换 RTF 不作废，
    // 清零会白白把芯片打回琥珀）；但换档/组后旧路径必不属于当前作用域，不清会跨组虚绿。
    if (
      prev.currentProfile !== s.currentProfile ||
      prev.currentGroup !== s.currentGroup
    ) {
      appStore.snapshotReadPath = null;
    }
    // 切档/切组后，单人替换卡的预览现场（previewedUid / matches / preview）已属于旧作用域，
    // 留着会让胶囊展示旧档的资料、替换命令指向旧档的 config.xml——必须清理。
    // query / imgPathInput 保留：搜索词和选图路径换档后仍可能有意义。
    appStore.viewer.preview = null;
    appStore.viewer.previewedUid = '';
    appStore.viewer.matches = [];
    appStore.viewer.matchIdx = 0;
    // 名单/快照预览的视图态也一并清零：旧档的 page/search/sort 在新档里没有意义，
    // 让 PagedResource 的 onReset 从自然顺序第 1 页看起（恢复 effect 的 _lastRosterVersion
    // 门控会阻止旧值覆盖，这里只是双保险）。
    appStore.rosterViewState.page = 0;
    appStore.rosterViewState.search = '';
    appStore.rosterViewState.searchDraft = '';
    appStore.rosterViewState.sortKey = null;
    appStore.rosterViewState.sortDesc = false;
    appStore.rosterViewState.newgenFilter = 'any';
    appStore.snapshotViewState.page = 0;
    appStore.snapshotViewState.search = '';
    appStore.snapshotViewState.searchDraft = '';
    appStore.snapshotViewState.newgenFilter = 'any';
    // 通知外部 store 作废与作用域绑定的状态（如 AI 数据源球员：旧 UID 在新档里可能不复存在）
    for (const hook of scopeResetHooks) hook();
  }
  appStore.snapshot = s;
  // 头像包探活：组变了（或还没有当前组的结论）就静默重探一次，顶栏就绪胶囊只认当前组的结论。
  if (
    !appStore.packProbing &&
    (!appStore.packProbe || appStore.packProbeGroup !== (s.currentGroup ?? ''))
  ) {
    void refreshPackProbe();
  }
}

/** 静默探活当前头像包（就绪胶囊用）：不写日志、不发进度，失败按未就绪处理。
 *  只采纳与发起时同组的结论，切组期间的旧结果直接丢弃。 */
export async function refreshPackProbe() {
  if (appStore.packProbing) return;
  const group = appStore.snapshot?.currentGroup ?? '';
  if (!group) {
    appStore.packProbe = null;
    appStore.packProbeGroup = '';
    return;
  }
  appStore.packProbing = true;
  try {
    const result = await api.probePack(group);
    if ((appStore.snapshot?.currentGroup ?? '') === group) {
      appStore.packProbe = result;
      appStore.packProbeGroup = group;
    }
  } catch {
    // 探活失败不打扰用户：真正的错误留给「检查完整性」按钮给出；这里只保证胶囊不误绿。
    if ((appStore.snapshot?.currentGroup ?? '') === group) {
      appStore.packProbe = null;
      appStore.packProbeGroup = group;
    }
  } finally {
    appStore.packProbing = false;
    // 探活期间切了组：旧组的结论已按组名丢弃，但新组不该停在「未探活」——补发一次。
    // 不补的话胶囊会一直是未确认态，直到下一次 applySnapshot 恰好没在探测。
    if ((appStore.snapshot?.currentGroup ?? '') !== group) void refreshPackProbe();
  }
}

/** 「后端名单缓存已填充」的单点标记（扫描 RTF/.fm 成功、替换成功三处调用）。
 *  source 只有扫描调用传：替换收尾沿用扫描时记下的来源，不覆盖。
 *  失败/取消**不调**：后端不把缓存写回空表（作用域没变），保留旧摘要与预览，省用户重扫一遍。 */
export function markRosterFilled(
  scan: RtfScanResult | null,
  source?: { kind: 'rtf' | 'fm' | 'memory'; path: string },
) {
  appStore.lastRtfScan = scan;
  if (source) {
    appStore.rosterSource = source;
    appStore.rosterSourceTab = source.kind; // 来源 Tab 跟随最近一次成功扫描，下次进存档台直接停在这条路线
  }
  appStore.rosterReady = true;
  appStore.rosterVersion++; // 触发名单预览重载（旧查询结果已过期）
}

/** 「快照已读入缓存」的单点标记（读取快照成功、替换成功两处调用）；失败/取消不改 config.xml，不调。 */
export function markSnapshotRead(xmlPath: string) {
  appStore.snapshotReadPath = xmlPath;
  appStore.snapshotVersion++; // 同路径重读也生效，触发快照预览重载
}

/** 写盘成功后的统一刷新出口（批量/单人/AI 保存替换、AI 自动替换共用）。
 *  【为什么必须是单点】快照预览的重载键是 `xmlPath|snapshotVersion`，名单头像的装载键也含
 *  snapshotVersion；只 refreshSnapshot 不递增版本，同一个 config.xml 路径下界面会继续展示
 *  替换前的旧映射——这正是自动替换与单人替换此前的缺口。 */
export async function refreshAfterMappingWrite() {
  await refreshSnapshot();
  const xmlPath = appStore.snapshot?.configXml?.path;
  // 有快照路径就走 markSnapshotRead（顺带置已读路径）；没有也要抬版本，否则头像不会重取
  if (xmlPath) markSnapshotRead(xmlPath);
  else appStore.snapshotVersion++;
}

/** 跑完的进度条在状态栏保留多久（毫秒）：留出看得见 100% 的时间，到点自动清回「就绪」。 */
export const BAR_LINGER_MS = 20_000;

// 待清空的定时器（普通模块变量，非响应式）。同一时刻只留一个：后来的任务/替换会重排。
let barClearTimer: ReturnType<typeof setTimeout> | null = null;

/** 撤掉待清空的定时器（新任务开始、替换推进、已清空时调用）。 */
function cancelBarClear() {
  if (barClearTimer !== null) {
    clearTimeout(barClearTimer);
    barClearTimer = null;
  }
}

/** 安排 BAR_LINGER_MS 后清空状态栏两条进度；重复调用只保留最后一次。 */
function scheduleBarClear() {
  cancelBarClear();
  barClearTimer = setTimeout(() => {
    barClearTimer = null;
    // 这 20 秒里用户可能又点了扫描或开始了替换：状态栏归它，别把新进度抹掉
    if (appStore.taskRunning || appStore.snapshot?.replacing) return;
    appStore.task = { status: '', value: 0, current: 0, total: 0 };
    appStore.progress = { status: '', value: 0, current: 0, total: 0 };
  }, BAR_LINGER_MS);
}

/** 包一层「轻量任务」：命令执行期间状态栏显示其进度（进度值由 task:progress 事件写入 appStore.task），
 *  四个扫描按钮都经它调用。点击先清空 task：后端读完文件才发第一条进度，不清会闪出上一个任务名。
 *  【互斥】同一时刻只允许一个轻量任务：task:progress 没有任务标识，两条任务并发时后到的进度会
 *  写到别人的任务名下，完成态也会互相清掉。重复触发直接拒绝，由调用方按普通错误处理。 */
export async function runTask<T>(label: string, fn: () => Promise<T>): Promise<T> {
  if (appStore.taskRunning) throw new Error(t.dialog.taskBusy);
  cancelBarClear(); // 新任务接管状态栏
  appStore.task = { status: label, value: 0, current: 0, total: 0 };
  appStore.taskRunning = true;
  try {
    const out = await fn();
    // 小包/空包几毫秒就返回，后端来不及上报——按它的口径补一个 100%，否则进度条一闪而过。
    // 放 try 里：命令抛错时保持 0%，别谎报完成。
    appStore.task = { ...appStore.task, value: 100, current: appStore.task.total };
    return out;
  } finally {
    appStore.taskRunning = false; // 失败也要复位，否则状态栏一直卡在任务态
    scheduleBarClear(); // 收尾排一次清空（失败也排：顺手收掉上一次替换的遗留进度）
  }
}

// inited 保证 initListeners 只真正执行一次；initPromise 让并发调用共享同一次初始化，
// 且失败后清空，允许下一次重试（旧实现在第一个 await 前就置 inited，一次失败即永久放弃）。
let inited = false;
let initPromise: Promise<void> | null = null;

/** 日志回填代次：LogDrawer 快速切级别会连发多次查询，只认最后一次的结果。 */
let logReloadSeq = 0;

/** 从 Rust 环形缓冲回填当前过滤条件下的日志历史。
 *  【为什么要锚点而不是「查询前记长度」】查询期间 log:batch 仍在追写显示列表，而 appendLogBatch
 *  在超过 MAX 时会 splice 头部，记下的下标随之漂移、slice 会切错。改用「历史快照的最后一行」当锚点：
 *  锚点之后的内容必然是查询开始后新到的，既不重复也不丢，且不依赖任何下标。 */
export async function reloadLogs() {
  const seq = ++logReloadSeq;
  const page = await api.queryLogs(logStore.level, logStore.only, 0, 10_000);
  if (seq !== logReloadSeq) return; // 已被更新的一次回查取代：本次结果作废，当前显示保持不动
  // 增量来自旧过滤视图，追加前必须按当前条件再过滤，避免切到「仅错误」后混入低级别日志。
  const newer = filterLines(
    newerThanHistory(logStore.lines, page.items),
    logStore.level,
    logStore.only,
  );
  clearDisplay();
  logStore.lines.push(...page.items, ...newer); // 历史在前、增量在后
  trimDisplay();
}

/** 订阅后端事件（App 挂载时调用一次）。onFinished 是替换结束时的回调。 */
export function initListeners(onFinished: (r: ReplaceResult) => Promise<void>): Promise<void> {
  if (inited) return Promise.resolve();
  if (initPromise) return initPromise; // 并发调用共享同一次初始化，不重复订阅
  initPromise = (async () => {
    // 逐个订阅：任一失败就把已建立的订阅撤掉再抛，避免「部分订阅」状态下重试导致重复收事件。
    // 【先订阅再回填/首快照】（§12.2）：旧顺序「先查询后订阅」会丢查询窗口内的替换/任务事件；
    // 调换后回填期间到达的 log:batch 由 reloadLogs 按锚点合并（newerThanHistory），不重不丢，
    // 启动订阅开始前 emit 的历史行仍由回填本身覆盖。
    const unlisteners: UnlistenFn[] = [];
    try {
      // 替换进度：后端每进入一个阶段（及阶段内每推进一项）emit 一次，存进 appStore.progress。
      unlisteners.push(
        await listen<ProgressPayload>('replace:progress', (e) => {
          appStore.progress = e.payload;
          cancelBarClear(); // 替换推进接管状态栏，别让上次排的清空把替换进度抹掉
          // 替换一开始推进就清掉轻量任务留下的 100% 收尾态，否则取消后状态栏显示的是旧任务的 100% 而非替换真实百分比
          if (appStore.task.value > 0) {
            appStore.task = { status: '', value: 0, current: 0, total: 0 };
          }
        }),
      );
      // 轻量任务进度：与 replace:progress 分开存，两条通道同时存在互不覆盖。
      unlisteners.push(
        await listen<TaskProgressPayload>('task:progress', (e) => {
          appStore.task = e.payload;
        }),
      );
      // 替换完成：记结果、刷新快照（replacing 变 false）、按需打缓存标记、排进度清空、回调弹窗。
      unlisteners.push(
        await listen<{
          result: Exclude<ReplaceResult, ''>;
          roster: RtfScanResult | null;
        }>('replace:finished', async (e) => {
          appStore.lastResult = e.payload.result;
          // 「缓存已填充」标记只在成功时打：失败/取消保留替换前的摘要与预览，用户不必重扫（详见 markRosterFilled）。
          // 替换只消费缓存，来源沿用扫描命令记下的那份，不覆盖。
          if (e.payload.result === 'finished') {
            markRosterFilled(e.payload.roster);
          }
          // 统一写后刷新出口（批量替换）：成功才抬 snapshotVersion（头像要重取）；
          // 失败 / 取消只需重拉快照，不必让全表头像重读。
          try {
            if (e.payload.result === 'finished') await refreshAfterMappingWrite();
            else await refreshSnapshot();
          } finally {
            // 刷新失败也不能吞掉收尾：进度清理和结果回调都必须执行。
            scheduleBarClear(); // 跑完（成功/失败/取消都一样）把进度条留 20 秒再清回「就绪」
            await onFinished(e.payload.result);
          }
        }),
      );
      // 日志批量事件：新日志追写到前端列表。
      unlisteners.push(
        await listen<import('../types').LogLine[]>('log:batch', (e) => {
          appendLogBatch(e.payload);
        }),
      );
    } catch (e) {
      for (const un of unlisteners) un();
      throw e;
    }
    await refreshSnapshot(); // 订阅建立后拉一次全局快照，界面立即有数据可渲染
    await reloadLogs();
    inited = true;
  })().finally(() => {
    initPromise = null; // 成功后可重复调用（inited 已挡住）；失败后置空才允许重试
  });
  return initPromise;
}
