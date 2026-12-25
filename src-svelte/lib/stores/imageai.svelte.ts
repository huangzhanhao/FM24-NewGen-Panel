/** AI 生图工作台状态（runes）。配置来自后端双来源文件，Key 不经前端持久化；
 *  queue 是后端快照的镜像（唯一写入方 setQueue），事件订阅为进程级（App 挂载时调用 initQueueListeners 一次）。 */
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { api } from '../services/api';
import { appStore, onScopeReset, refreshAfterMappingWrite, refreshSnapshot } from './app.svelte';
import { loadImageBlobUrl } from '../services/images';
import { t } from '../text';
import type {
  AutoReplaceEvent,
  AutoReplaceStart,
  AutoReplaceSummary,
  Capabilities,
  GenErrorKind,
  GenRequest,
  GenSettings,
  GeneratedImage,
  ImageConfig,
  PromptTemplate,
  ProviderConfig,
  QueueEntry,
  QueueStatus,
  QueueFinished,
  QueueProgress,
  SaveMode,
  SizeRules,
} from '../types';

/** 模板变量说明（与后端 build_vars 的实际产出键一一对应）。
 *  发长码不产出变量：发型词库按发长码分档，选出的风格词自带长度语义。 */
export const VARIABLE_HINTS: ReadonlyArray<readonly [string, string]> = [
  ['name', '姓名'], ['ethnicity', '种族'], ['hairColor', '发色'],
  ['skinCode', '肤色'], ['hairStyle', '发型样式'], ['beard', '胡须'],
  ['identity', '身份'], ['shot', '景别'],
  ['gender', '性别'], ['age', '年龄'], ['height', '身高'],
  ['primaryNat', '国籍码'], ['secNat', '第二国籍码'], ['nationality', '国籍'],
  ['club', '俱乐部'], ['jersey', '球衣'], ['kitDetail', '球衣细节'], ['based', '联赛地区'], ['career', '生涯归属'],
  ['expression', '表情'], ['pose', '动作'], ['lighting', '打光方向'], ['bgTone', '背景'],
  ['ca', 'CA'], ['pa', 'PA'], ['uid', 'UID'],
];

/** 已注册变量名集合（与上面 VARIABLE_HINTS 同源）：未知键提示的唯一判据。 */
const KNOWN_VARIABLES: ReadonlySet<string> = new Set(VARIABLE_HINTS.map(([key]) => key));

/** 正文里出现、但**不是**已注册变量的占位符键名（去重、按首次出现顺序）。
 *  解析口径与后端 `image_ai::render` 一致：`{{` 到最近 `}}` 之间是表达式，首个 `|` 之前为键（两侧空白忽略）。
 *  只用于**非阻断提示**：未知键不会被替换，渲染时按默认值或空文本输出，不拦下生成/入队。 */
export function unknownPlaceholders(body: string): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  for (const m of body.matchAll(/\{\{([\s\S]*?)\}\}/g)) {
    const key = (m[1] ?? '').split('|')[0].trim();
    if (!key || KNOWN_VARIABLES.has(key) || seen.has(key)) continue;
    seen.add(key);
    out.push(key);
  }
  return out;
}

/** 解析 宽×高（小写 `x`）/「宽*高」尺寸。 */
export function parseSize(s: string): [number, number] | null {
  const m = /^(\d+)[x*](\d+)$/.exec(s.trim());
  return m ? [Number(m[1]), Number(m[2])] : null;
}

/** Seed 官方取值上限（百炼四份文生图 API 参考口径一致：[0, 2147483647]）。 */
export const SEED_MAX = 2147483647;

/** 解析 Seed 输入：空串/非数字/负数/超官方上限一律视为随机（null）。
 *  输入框是 number 型且声明了 min/max，但浏览器不拦手输的越界值 ⇒ 生效判定只能在这里兜；
 *  越界时的可见提示见 imageaiStore.seedOutOfRange，别让用户以为超限值生效了。 */
export function parseSeed(s: string): number | null {
  if (s.trim() === '') return null;
  const n = Number(s);
  return Number.isFinite(n) && n >= 0 && n <= SEED_MAX ? Math.trunc(n) : null;
}

/** 采样步数：留空 = 不发送（用服务端默认）；非数字按不发送处理。 */
function parseSteps(s: string): number | null {
  if (s.trim() === '') return null;
  const n = Number(s);
  return Number.isFinite(n) && n >= 1 ? Math.trunc(n) : null;
}

/** 引导系数：留空 = 不发送（用服务端默认）；非数字按不发送处理。 */
function parseGuidance(s: string): number | null {
  if (s.trim() === '') return null;
  const n = Number(s);
  return Number.isFinite(n) && n >= 0 ? n : null;
}

/**
 * 自由尺寸的前端预校验（与 Rust provider 层共享的 validate_size 同口径）；返回 null = 通过。
 * 这里只是「早提示」UX：权威判定在 Provider 层（image_ai_providers），前端放行不代表后端一定放行，
 * 因此该函数只做提示，不据此跳过任何后端调用。
 */
export function validateSizeRules(size: string, rules: SizeRules | null | undefined): string | null {
  if (!rules) return null;
  const p = parseSize(size);
  if (!p) return t.gen.sizeError.format;
  const [w, h] = p;
  if (rules.minSide && (w < rules.minSide || h < rules.minSide))
    return t.gen.sizeError.minSide(rules.minSide);
  if (rules.maxSide && (w > rules.maxSide || h > rules.maxSide))
    return t.gen.sizeError.maxSide(rules.maxSide);
  const total = w * h;
  if (rules.totalMin && total < rules.totalMin)
    return t.gen.sizeError.totalMin(Math.round(Math.sqrt(rules.totalMin)));
  if (rules.totalMax && total > rules.totalMax)
    return t.gen.sizeError.totalMax(Math.round(Math.sqrt(rules.totalMax)));
  if (rules.ratioMin || rules.ratioMax) {
    const ratio = w / h;
    if ((rules.ratioMin && ratio + 1e-4 < rules.ratioMin)
      || (rules.ratioMax && ratio - 1e-4 > rules.ratioMax)) {
      return t.gen.sizeError.ratio(
        rules.ratioMin ? Math.round(rules.ratioMin * 100) / 100 : 0,
        rules.ratioMax ? Math.round(rules.ratioMax * 100) / 100 : 0,
      );
    }
  }
  return null;
}

/**
 * 「档位串模型」（wan 的 1K/2K/4K、火山 Seedream 的 1K/1.5K/2K…）选「自定义…」时的起步宽高：
 * 这些模型的预设解析不出宽高，直接取该模型声明的**像素下限**当最小合法正方形——
 * 总像素下限（`totalMin`）开方即边长；只有单边下限（`minSide`）时用它；
 * 两者都没声明（自建 OpenAI 兼容服务）则保持历史字面量 350×350。
 */
export function customSizeStart(rules: SizeRules | null | undefined): [number, number] {
  const floor = rules?.totalMin ? Math.ceil(Math.sqrt(rules.totalMin)) : (rules?.minSide ?? 0);
  const side = floor > 0 ? floor : 350;
  return [side, side];
}

/**
 * 尺寸字面量的**形态**：档位串（wan / 火山 Seedream 的 `1K`、`1.5K`、`2K`、`4K`）还是像素对
 * （`1024x1024`、百炼的 `1024*1024`）。`null` ＝ 两者都不是（空串、脏值）。
 * 像素形态直接复用 [`parseSize`] 的同一判据（同一个正则），不另立第二份宽×高的定义。
 */
function sizeForm(size: string): 'tier' | 'pixel' | null {
  const v = size.trim();
  if (/^\d+(\.\d+)?[Kk]$/.test(v)) return 'tier';
  return parseSize(v) ? 'pixel' : null;
}

/**
 * 某组预设**能接受**哪些形态。必须看整份列表、不能只看第一条：dashscope 万相 2.7 的预设就是
 * 「`1K/2K/4K` 档位串 + 官方推荐像素值」混排（见 `src-tauri/src/image_ai_providers/dashscope.rs`
 * 的 `wan27_caps`：`tiers.chain(pixels)`），按首元素一刀切会把用户自选的像素值误判成跨形态、
 * 每次切模型都白归位一次。
 */
function presetForms(presets: readonly string[]): { tier: boolean; pixel: boolean } {
  let tier = false;
  let pixel = false;
  for (const p of presets) {
    const f = sizeForm(p);
    if (f === 'tier') tier = true;
    else if (f === 'pixel') pixel = true;
  }
  return { tier, pixel };
}

/**
 * 自由尺寸模型（`caps.sizes` 为空）需要的像素值——切模型时从档位串归位用、切服务商时起步用，
 * 两处同一个口径。优先取该模型声明的**像素下限**
 * （`totalMin` 开方＝最小合法正方形；只有 `minSide` 时用它），两者都没声明就用 1024×1024——
 * 这是各家生图模型最常见的正方形出图档（魔搭/硅基流动千问系列的 1K 档就是它）。
 * 这里刻意不用 [`customSizeStart`] 的 350×350 兜底：那是「自定义…」输入框的**起步值**，
 * 而这里要的是一个「真要发出去」的取值。
 */
function tierToPixel(rules: SizeRules | null | undefined): string {
  if (rules?.totalMin || rules?.minSide) {
    const [side] = customSizeStart(rules);
    return `${side}x${side}`;
  }
  return '1024x1024';
}

/**
 * 切模型时把尺寸收口成新模型**真能接受**的字面量——只在「跨形态」时归位，同形态一律原样返回。
 *
 * 为什么必须归位：档位串（`1K`）发给只认像素的模型（z-image、千问 3.0 一类）会被厂商判非法，
 * `start_queue` 执行到该条目时拒绝；反向（像素值发给只认档位的火山 Seedream）同理。
 * 为什么同形态不动：值可能不在新预设里，但那是用户有意挑的自定义尺寸，UI 会落在「自定义…」
 * 并走 `sizeRules` 校验（既有设计，别顺手改成「不在预设就归位」）。
 *
 * 边界：
 * - 模型明细缺失（该模型已从配置里删掉）：无从判断形态，保留原值，不猜。
 * - `caps.sizes` 为空（自由尺寸模型）：没有预设可归位；像素值/脏值原样保留，唯独档位串它不认
 *   → 推一个合法像素值（依据见 [`tierToPixel`]）。
 * - 当前值两种形态都不匹配（空串/脏值）：按「不属于任何形态」处理，归位首个预设；无预设则不动。
 */
function fitSizeToModel(current: string, caps: Capabilities | undefined): string {
  if (!caps) return current;
  const presets = caps.sizes ?? [];
  const form = sizeForm(current);
  if (presets.length === 0) return form === 'tier' ? tierToPixel(caps.sizeRules) : current;
  const accepts = presetForms(presets);
  if (form === 'tier') return accepts.tier ? current : presets[0];
  if (form === 'pixel') return accepts.pixel ? current : presets[0];
  return presets[0];
}

export const imageaiStore = $state({
  config: null as ImageConfig | null,
  providerId: 'openai',
  model: '',
  templateId: 'default',
  prompt: '',
  /** 最近一次后端组装为「发色未知（hair_color=1）」挑中的合法发色码（null=未随机）。
   *  提示词渲染与存图目录共用这一个值：随生成请求下发、后端写入画廊记录，落点阶段回查同一个码。 */
  hairColorCode: null as number | null,
  /** 输入框是否被手工改过。未改 → 每次生成都重掷随机细节（组装新提示词再发出）；
   *  改过 → 原样发送框内文本，不用后端组装结果覆盖用户的修改。 */
  promptDirty: false,
  /** 最近一次后端组装里「用了模板默认值兜底」的占位符键（不拦生成，只提示）。
   *  框内被手工改过（promptDirty）或换成自己写的文本时清空——那时提示已不对应当前正文。 */
  promptDefaults: [] as string[],
  negative: '',
  size: '350x350', // 不在任何模型预设里时 UI 自动落「自定义…」
  n: 1,
  quality: 'auto',
  seed: '',
  steps: '', // 采样步数（硅基流动 num_inference_steps / 魔搭 steps）；留空或模型不支持时不发送
  guidance: '', // 引导系数（硅基流动 guidance_scale / 魔搭 guidance）；留空或模型不支持时不发送
  promptExtend: true, // 百炼智能改写；默认随模型能力走，切服务商/模型时归位
  watermark: false, // 「AI生成」水印，官方默认关；仅模型支持时发送
  outputFormat: 'png' as 'png' | 'jpeg', // 输出图片格式；仅模型声明 output_format 能力时发送
  promptExtendMode: 'direct', // 改写模式 direct/agent；仅 3.0 支持，切模型归位官方默认档
  enableThinking: true, // 思考模式；官方默认开，且仅改写开启时生效
  callMode: 'sync' as 'sync' | 'async', // 调用方式；仅支持异步的模型可选，切服务商/模型时归位同步
  generating: false,
  results: [] as GeneratedImage[],
  /** 载入的持久画廊记录（跨会话留存）。只收「字节还在」的条目：图已被会话清理的记录不进画廊，
   *  去重与合并见 gallery 派生。 */
  records: [] as GeneratedImage[],

  /** 哪些服务商「已设置 Key」。密文随服务商行落盘、明文只进后端会话内存，且永不回传前端；
   *  刷新后由 getProviderKeyState 认回，判断依据只有布尔。 */
  keysSet: {} as Record<string, boolean>,

  /** 生图数据源球员（名单/单人预览入口写入）。null = 变量走模板默认值、手填 prompt 生效；
   *  有数据源时单张/批量均改走 preview_prompt，按该球员的名单记录渲染模板正文。 */
  sourcePlayer: null as { uid: string; name: string } | null,

  // ---- 批量生成队列：queue 是后端快照的镜像，唯一写入方是 setQueue --------------------------------------------------
  queue: [] as QueueEntry[],
  /** 由 setQueue 按快照派生（存在 running 条目即在跑）；queueStart 例外地乐观置位。 */
  queueRunning: false,
  /** 已请求取消、但队列尚未完全收尾。取消只拦「还没提交」的请求：未派发条目立刻变「已取消」，
   *  已提交的那条**不再中断**，只能等本次响应返回（结果照常落盘并记画廊）——执行中没有任何
   *  检查点，故这段真空期可能长达一整个请求；必须有反馈，否则用户会以为按钮没生效而反复点。 */
  queueCancelling: false,
  /** 最近一次队列进度事件载荷（驱动队列坞进度条）；订阅是进程级的，切走 AI 台事件不丢。 */
  queueProgress: null as QueueProgress | null,
  /** 最近一次批量收尾摘要；下次 queueStart 时复位。 */
  queueFinished: null as QueueFinished | null,
  /** 启动方式：true = 全自动（点启动即提交，原行为）；false = 手动确认（逐条核对参数后才启动）。
   *  会话内状态，不落盘——它是一次操作时的选择，不是用户偏好。
   *  【全自动同时决定生成后的去向】后端在本批收尾后把成功出图按 UID **整批一次**写入 config.xml
   *  （作用域与备份开关随启动固化，见 queueStart）；手动确认只生成、不替换。 */
  queueAutoConfirm: true,
  /** 「全自动」批次收尾自动替换的汇总（gen:queue:autoreplace 事件写入；下次 queueStart 复位）。
   *  null = 本批未开自动替换、尚无结果、或没有成功条目。 */
  queueAutoReplace: null as AutoReplaceSummary | null,
  /** 收尾自动替换正在写 config.xml/快照（gen:queue:autoreplace:start → 汇总事件之间）。
   *  后端同时持有全局写锁；前端据此在事件往返的空窗里也禁用切档与保存。 */
  queueAutoReplacing: false,
  /** 当前批次的关联 id（queueStart 生成并随 start_queue 传给后端）。
   *  开始/汇总事件原样带回；与它不一致的事件一律是上一批迟到的，必须丢弃。 */
  queueBatchId: null as string | null,
  /** 手动模式下被核对的那一条（右侧工作台此刻装的是该行的参数，见 queueBorrowForm）。会话内、不落盘：
   *  它只是「现在在看哪一条」的临时光标，刷新后重新点一行即可。 */
  queueSelectedId: null as string | null,
  /** 已逐条确认过的条目 id。确认后再改参数会清掉对应键（绿退橙）——由工作台卡的冒泡
   *  input/change 触发（见 GenSettingsCard 的 onCardEdited），不做字段比较：交互即视为「可能改过」。
   *  指向已移除条目的残留键无副作用（读时按 id 判断）。 */
  queueConfirmedIds: {} as Record<string, boolean>,
  /** 借用中：表单此刻属于某条队列行。归位 effect 与 provider/model 选择器据此让路。 */
  queueBorrowing: false,
  /** 名单表格勾选（key=uid）。切组/换名单/翻页不清空——勾选跟随球员。 */
  selectedInTable: {} as Record<string, boolean>,

  get provider() {
    return this.config?.providers.find((p) => p.id === this.providerId) ?? null;
  },
  /** 生成图保存位置模式（缺省按 generated = 另存到别处，与既有行为一致）。 */
  get saveMode(): SaveMode {
    return this.config?.settings.saveMode ?? 'generated';
  },
  /** 「另存到别处」自定义目录（空串 = 头像包内 _generated）。 */
  get customSaveDir(): string {
    return this.config?.settings.customSaveDir ?? '';
  },
  /** 当前模型明细；无明细行但等于服务商默认模型时合成通用能力（与后端 Config::model 兜底同口径）：
   *  不限张数、高级参数一律不发。 */
  get modelInfo() {
    const found = this.provider?.models.find((m) => m.model === this.model);
    if (found) return found;
    if (this.model && this.model === this.provider?.defaultModel) {
      return {
        model: this.model,
        capabilities: {
          sizes: [],
          maxN: 0,
          supportsQuality: false,
          supportsSeed: false,
          supportsSteps: false,
          supportsGuidance: false,
          supportsNegativePrompt: false,
          supportsResponseFormat: false,
          supportsOutputFormat: false,
          qualities: [],
          supportsPromptExtend: false,
          supportsWatermark: false,
          maxPromptChars: 0,
          sizeRules: null,
          supportsN: true,
          promptExtendDefault: false,
        },
      };
    }
    return null;
  },
  /** 提示词超出当前模型上限（CTA 禁用 + 生成设置卡计数标红共用）；上限未声明时恒不超限。 */
  get promptOver(): boolean {
    const limit = this.modelInfo?.capabilities?.maxPromptChars ?? 0;
    return limit > 0 && this.prompt.length > limit;
  },
  /** 尺寸违规信息（CTA 禁用/title + 生成设置卡自定义行共用）；null = 通过。
   *  预设尺寸天然合法（含 wan 的 "1K/2K" 档位串，本就不是 WxH 格式），只有非预设值
   *  （自定义宽高、或无预设模型的兜底值）才走 sizeRules——避免档位串误报格式错误。 */
  get sizeError(): string | null {
    const caps = this.modelInfo?.capabilities;
    if (!caps?.sizeRules || caps.sizes.includes(this.size)) return null;
    return validateSizeRules(this.size, caps.sizeRules);
  },

  /** Seed 超出官方取值范围 [0, SEED_MAX]：输入框标红 + 悬停说明。
   *  非数字/负数不在此列（那是既有的「非法即随机」契约，用户一眼就知道自己填错了）；
   *  只有「看着像合法 seed 但超上限」才需要提示，因为生成时会被 parseSeed 静默按随机处理。 */
  get seedOutOfRange(): boolean {
    const s = this.seed.trim();
    if (s === '') return false;
    const n = Number(s);
    return Number.isFinite(n) && n > SEED_MAX;
  },

  /** 全局勾选数（不校验 uid 是否仍在当前页）。名单表格按钮用的是组件内自算的「当前页勾选数」。 */
  get selectedCount() {
    return Object.values(this.selectedInTable).filter(Boolean).length;
  },

  /** 画廊数据源 = 本会话新增 results ∪ 载入的持久 records，按图 id 去重。
   *  去重时本会话结果优先：它带可用的 blob URL，而同一张图的持久记录 url 可能为空（或未加载）。 */
  get gallery(): GeneratedImage[] {
    const seen = new Set<string>();
    const out: GeneratedImage[] = [];
    for (const r of this.results) {
      if (seen.has(r.id)) continue;
      seen.add(r.id);
      out.push(r);
    }
    for (const r of this.records) {
      if (seen.has(r.id)) continue;
      seen.add(r.id);
      out.push(r);
    }
    return out;
  },
});

/** 作用域变更（切档/切组/换名单）时作废数据源球员：旧 UID 在新档里可能根本没有这个人，
 *  留着会让数据源卡显示一个查不到的球员，生成时又按新作用域解释该 UID。 */
onScopeReset(() => {
  imageaiStore.sourcePlayer = null;
});

/** 是否符合「写盘中的忙碌」：后端 replacing 与「全自动收尾替换」共用这一个判据。
 *  自动替换开始事件先置 queueAutoReplacing，异步 refreshSnapshot 才让 snapshot.replacing 变 true，
 *  中间这段时间若只看 appStore.busy，扫描/路径设置按钮仍可点。SetupCard 等卡据此禁用。 */
export function writeBusy(): boolean {
  return (appStore.busy ?? false) || imageaiStore.queueAutoReplacing;
}

/** 在途加载承诺：名单预览入队与 AI 面板挂载可能同时触发加载（或用户连点），共享同一次 IPC；
 *  失败后承诺清空，允许下次进入时重试。 */
let loadPromise: Promise<void> | null = null;

/** 完整初始化是否已跑完（config + Key 状态 + 模板应用 + 画廊）。
 *  【为什么要单独一个标记】config 一赋值就非空，若拿它当「已水合」，另一个调用方会看到 config
 *  就去用尚未归位的 provider/模板/画廊状态。 */
let hydrated = false;
/** 持久画廊记录是否成功载入过：失败后允许下次进入 AI 台重试，而不是只能等队列收尾刷新。 */
let galleryLoaded = false;

/** 拉取后端配置并选中默认服务商/模板；完整水合过时立即兑现，保留面板 onMount 的懒加载语义。 */
export function loadImageState(): Promise<void> {
  // config 被清空（重置/换环境）即视为未水合：重新走一遍完整初始化
  if (hydrated && imageaiStore.config) return Promise.resolve();
  if (!loadPromise) {
    hydrated = false;
    galleryLoaded = false; // 重新水合时记录也要重拉
    loadPromise = (async () => {
      imageaiStore.config = await api.getImageAiState();
      // Key 已加密落盘：后端只回「哪些服务商配了 Key」（id 列表），据此点亮 keysSet。
      // 失败不阻断——最坏情况是界面显示未设置、生成时后端仍能取到 Key。
      try {
        // 整表重建而不是逐条置 true：后端列表是唯一事实源，删服务商/清 Key 后旧标记必须消失。
        const ids = await api.getProviderKeyState();
        imageaiStore.keysSet = Object.fromEntries(ids.map((id) => [id, true]));
      } catch {
        // 忽略：留待用户重新输入，或下次进入时再拉
      }
      selectProvider(imageaiStore.config.settings.defaultProviderId || 'openai');
      const tpl =
        imageaiStore.config.templates.find((x) => x.id === imageaiStore.templateId) ??
        imageaiStore.config.templates[0];
      if (tpl) await applyTemplate(tpl.id);
      // 画廊记录与 config 同批拉取；记录是次要信息，失败不阻断工作台可用性。
      try {
        await ensureGalleryLoaded();
      } catch {
        // 忽略：galleryLoaded 仍为 false，下次进入 AI 台时 ensureGalleryLoaded 会重试
      }
      hydrated = true;
    })().finally(() => {
      loadPromise = null;
    });
  }
  return loadPromise;
}

/** 载入持久画廊记录（已成功载过则跳过）。失败向上抛，调用方决定是否提示；
 *  另有一个静默调用点（进入 AI 台时），保证首次失败后还能重试。 */
export async function ensureGalleryLoaded(): Promise<void> {
  if (galleryLoaded) return;
  await loadGalleryRecords();
  galleryLoaded = true;
}

/** 载入持久画廊记录并预读成 blob URL。
 *  只收**图还在**的记录：`imageAvailable=false` / 无 path（会话临时目录已被清理）或字节读不出来的，
 *  渲染出来只是一个「图片已不在」的空框，一排空框对用户没有信息量，直接不进画廊。
 *  单张读取失败只跳过该张，不阻塞整批。 */
/** 画廊刷新代次：队列收尾、自动替换汇总、进入工作台都可能同时触发，只认最后一次的结果，
 *  否则较早完成的一次会覆盖较新记录、还会回收另一轮刚建立的 blob URL。 */
let gallerySeq = 0;

export async function loadGalleryRecords() {
  const seq = ++gallerySeq;
  const items = await api.getGallery();
  if (seq !== gallerySeq) return; // 过期的一轮：还没建任何 URL，直接放弃
  const recs: GeneratedImage[] = [];
  for (const it of items) {
    if (!it.imageAvailable || !it.path) continue;
    // 【不预读字节】记录先只带元数据上屏，图片由可见卡片按需取（ensureGalleryImage）。
    // 旧实现为每张历史图建立 blob：进一次 AI 台就是「历史张数 × 整图字节」的读取与常驻内存，
    // 几十张以后首屏明显卡顿，且绝大多数图用户根本不会看。
    // savedPath/savedName 来自 GalleryItem（Rust 的 #[serde(flatten)] 把记录字段平铺到顶层）；
    // 后端对从未保存过的记录省略该键，这里统一收敛成 null，渲染端只判空。
    // uid/name 必须透传：画廊卡要靠它把图保存回自己的球员（丢了就只能靠工作台手选）。
    recs.push({
      id: it.id,
      path: it.path,
      url: '',
      imageAvailable: it.imageAvailable,
      removable: false,
      savedPath: it.savedPath ?? null,
      savedName: it.savedName ?? null,
      uid: it.uid ?? null,
      name: it.name ?? null,
    });
  }
  // 【blob 回收】records 是整表替换，旧表里的 blob URL 不 revoke 就永远泄漏（每个背后是整张图的字节）；
  // 队列每收尾一次都会重拉一遍，长会话就是线性增长。只在 recs 建完之后做：中途抛异常时旧表仍然完好，
  // 也绝不碰 results 的 URL——同一张图可能在两边各持一份，results 那份还在展示。
  for (const old of imageaiStore.records) {
    if (old.url) URL.revokeObjectURL(old.url);
  }
  imageaiStore.records = recs;
}

/** 正在读取的图片 id：同一张图被快速滚过多次时只读一次（IntersectionObserver 会重复触发）。 */
const galleryLoading = new Set<string>();

/** 按需取图：卡片进入可见区时调用，读字节 → 建 blob URL → 写回该条记录。
 *  - 只读 `imageAvailable !== false` 且还没 URL 的记录；
 *  - 读取期间记录被整表替换（队列收尾/重新进工作台）：立刻回收，不回写到新表；
 *  - 读不出来 = 图已不在：置 imageAvailable=false，卡片转占位，不再反复重试。 */
export async function ensureGalleryImage(id: string): Promise<void> {
  const rec =
    imageaiStore.records.find((r) => r.id === id) ?? imageaiStore.results.find((r) => r.id === id);
  if (!rec || rec.url || !rec.path || rec.imageAvailable === false) return;
  if (galleryLoading.has(id)) return;
  galleryLoading.add(id);
  try {
    const url = await loadImageBlobUrl(rec.path);
    const current =
      imageaiStore.records.find((r) => r.id === id) ?? imageaiStore.results.find((r) => r.id === id);
    if (!current) {
      URL.revokeObjectURL(url); // 记录已被换掉：这张 URL 没有人会回收了
      return;
    }
    current.url = url;
  } catch {
    rec.imageAvailable = false; // 与「图已不在」等价：转占位，避免滚动时反复重试
  } finally {
    galleryLoading.delete(id);
  }
}

/** 采样步数 / 引导系数随模型归位：支持则回模型声明默认值，不支持则留空（不发送）。 */
function resetStepsGuidance() {
  const caps = imageaiStore.modelInfo?.capabilities;
  imageaiStore.steps = caps?.supportsSteps && caps.stepsDefault ? String(caps.stepsDefault) : '';
  imageaiStore.guidance =
    caps?.supportsGuidance && caps.guidanceDefault ? String(caps.guidanceDefault) : '';
}

/** 顶部服务商 / 模型下拉在参数卡之外，不会触发卡内的 onCardEdited：
 *  换服务商或模型就等于换这条任务要发的请求，已确认标记必须打回未确认。 */
function clearConfirmedForSelected() {
  const id = imageaiStore.queueSelectedId;
  if (id) delete imageaiStore.queueConfirmedIds[id];
}

export function selectProvider(id: string) {
  clearConfirmedForSelected();
  imageaiStore.providerId = id;
  imageaiStore.model = imageaiStore.provider?.defaultModel ?? '';
  // 尺寸从新模型的首个预设起步；预设为空（自由尺寸模型，只有 sizeRules）时按该模型声明的像素
  // 下限起步。这里不能用 350×350 兜底：那是「自定义…」输入框的起步值，低于绝大多数模型的下限，
  // 一切到自由尺寸的服务商就开局报红。
  const caps = imageaiStore.modelInfo?.capabilities;
  imageaiStore.size = caps?.sizes.length ? caps.sizes[0] : tierToPixel(caps?.sizeRules);
  imageaiStore.n = 1;
  imageaiStore.seed = '';
  resetStepsGuidance();
  imageaiStore.quality = 'auto';
  // 改写开关回该模型的官方默认（千问/万相开、z-image 关），不把上一家的选择带过来。
  imageaiStore.promptExtend = imageaiStore.modelInfo?.capabilities.promptExtendDefault ?? true;
  // 水印回该模型声明的官方默认（火山 Seedream 全系列 false），同样不把上一家的选择带过来。
  imageaiStore.watermark = imageaiStore.modelInfo?.capabilities.watermarkDefault ?? false;
  // 输出格式回适配器默认 png（能力位只声明「可设」，没有逐模型默认值可读）。
  imageaiStore.outputFormat = 'png';
  // 调用方式随模型复位：不同模型异步支持不同，不把上一家的选择带过来（与 promptExtend 同口径）。
  imageaiStore.callMode = 'sync';
}

/** Key 明文只进后端会话内存（密文落盘）；空串＝清除。成功后同步「已设置」标记。 */
export async function setProviderKey(id: string, key: string) {
  await api.setProviderKey(id, key);
  imageaiStore.keysSet[id] = !!key.trim();
}

// ===================== 服务商 / 模板的写入出口（config 整包替换单点化） ==============================================
/** 保存/删除均以后端返回的全量 ImageConfig 单点写回；写回后兜一致性：当前 providerId/templateId
 *  若已不在新配置中（删的正是当前项）就地回退，否则下拉悬空、生图带着指向已删条目的脏参数发出去。 */
export async function saveProvider(provider: ProviderConfig) {
  imageaiStore.config = await api.saveProvider(provider);
  ensureProviderValid();
}

export async function deleteProvider(id: string) {
  imageaiStore.config = await api.deleteProvider(id);
  // 该 id 的 Key 已随后端配置行消失；前端标记一并清掉，避免同 id 重建后误显示「已设置」。
  imageaiStore.keysSet[id] = false;
  ensureProviderValid();
}

/** 更新生图设置（当前用于生成图保存位置：模式 + 自定义目录）并持久化到 image_ai.json。
 *  后端返回抹掉 Key 密文的全量配置，整包替换（与 saveProvider 同口径）。 */
export async function updateSaveSettings(
  patch: Partial<Pick<GenSettings, 'saveMode' | 'customSaveDir'>>,
) {
  const cfg = imageaiStore.config;
  if (!cfg) return;
  imageaiStore.config = await api.saveImageSettings({ ...cfg.settings, ...patch });
}

/** providerId 悬空时回退默认服务商；服务商还在但当前模型被删掉时回退该服务商的默认模型。
 *  【为什么要管 model】删除模型只顺移服务商自己的 defaultModel，不碰 imageaiStore.model：
 *  留着悬空 model 会让能力位/尺寸/提示词上限全空，生成被后端拒，界面却仍能点。 */
function ensureProviderValid() {
  const cfg = imageaiStore.config;
  if (!cfg) return;
  if (!cfg.providers.some((p) => p.id === imageaiStore.providerId)) {
    selectProvider(cfg.settings.defaultProviderId || 'openai');
    return;
  }
  const p = cfg.providers.find((x) => x.id === imageaiStore.providerId);
  if (p && imageaiStore.model && !p.models.some((m) => m.model === imageaiStore.model)) {
    selectModel(p.defaultModel || p.models[0]?.model || '');
  }
}

export async function saveTemplate(template: PromptTemplate) {
  imageaiStore.config = await api.savePromptTemplate(template);
  await ensureTemplateValid();
}

export async function deleteTemplate(id: string) {
  imageaiStore.config = await api.deletePromptTemplate(id);
  await ensureTemplateValid();
}

/** templateId 悬空时回退第一个模板（渲染失败向上抛，此时状态已切换一致）。 */
async function ensureTemplateValid() {
  const cfg = imageaiStore.config;
  if (!cfg || cfg.templates.some((t) => t.id === imageaiStore.templateId)) return;
  const fallback = cfg.templates[0];
  if (fallback) await applyTemplate(fallback.id);
}

export function selectModel(model: string) {
  clearConfirmedForSelected();
  imageaiStore.model = model;
  const caps = imageaiStore.modelInfo?.capabilities;
  // 尺寸只在**跨形态**时归位（档位串 1K/2K ↔ 像素 1024x1024，判据见 fitSizeToModel）：
  // 同形态内继续沿用旧值——原值不在新预设里也不动，UI 落「自定义…」，用户可能是有意沿用；
  // 跨形态必须换，否则发出去的是新模型根本不认的字面量（start_queue 执行到该条目时拒绝）。
  imageaiStore.size = fitSizeToModel(imageaiStore.size, caps);
  if (caps && imageaiStore.n > caps.maxN) imageaiStore.n = caps.maxN;
  // 改写默认值逐模型不同（z-image 关，开启即思考模式、单价翻倍）：切模型归位。
  imageaiStore.promptExtend = caps?.promptExtendDefault ?? true;
  // 水印默认值同样按模型声明存放（watermarkDefault）：切模型归位，不把上一个模型的开关带过来。
  imageaiStore.watermark = caps?.watermarkDefault ?? false;
  // 输出格式同理回默认 png：不同模型的可用格式集不同（火山 4.5/4.0 根本不吃该参数）。
  imageaiStore.outputFormat = 'png';
  // 采样步数 / 引导系数逐模型不同（硅基流动 Qwen-Image 不支持 guidance 等）：切模型归位。
  resetStepsGuidance();
  imageaiStore.promptExtendMode = caps?.promptExtendModeDefault || 'direct';
  imageaiStore.enableThinking = caps?.enableThinkingDefault ?? true;
  // 调用方式随模型复位：新模型未必支持异步（与 selectProvider 同口径）。
  imageaiStore.callMode = 'sync';
}

/** 模板渲染代次：快速连切模板时只让最后一次的渲染结果回填输入框。
 *  rerollCore 有 UID 守卫，但切模板改的是 templateId，与数据源无关，需要自己的序号。 */
let templateSeq = 0;

/** 选模板：回填负向文案，并把正文经后端组装一次写进输入框（与生成前同一实现）。
 *  有数据源时按该球员记录组装（含本轮随机细节），否则只把占位符展开成默认值。
 *  失败向上抛给调用方弹窗。 */
export async function applyTemplate(id: string) {
  const tpl = imageaiStore.config?.templates.find((x) => x.id === id);
  if (!tpl) return;
  const seq = ++templateSeq;
  imageaiStore.templateId = id;
  imageaiStore.negative = tpl.negative;
  const sp = imageaiStore.sourcePlayer;
  try {
    const rendered = sp
      ? await api.previewPrompt(sp.uid, id)
      : await api.renderPrompt(tpl.body);
    if (seq !== templateSeq) return; // 已被更晚的一次切模板取代：不覆盖新模板的正文
    imageaiStore.prompt = rendered.text;
    imageaiStore.promptDefaults = rendered.defaulted; // 「这些说法来自模板兜底」的提示源
    imageaiStore.hairColorCode = rendered.hairColorCode ?? null;
    imageaiStore.promptDirty = false;
  } catch (e) {
    if (seq !== templateSeq) return; // 过期请求的失败不再打扰用户
    // 失败时正文退回模板原文，不留上一个模板的残文；错误仍向上抛。
    imageaiStore.prompt = tpl.body;
    imageaiStore.promptDefaults = [];
    imageaiStore.hairColorCode = null;
    throw e;
  }
}

/** 设定生图数据源球员（名单行「去抽图」与单人预览「AI作图」共用入口）：
 *  随即用后端按该球员记录组装一版提示词回填输入框（含本轮随机细节），供用户查看与修改。 */
export function setSourcePlayer(uid: string, name: string) {
  imageaiStore.sourcePlayer = { uid, name };
  void assembleForSource(uid);
}

/** 重掷内核：组装 → 竞态守卫 → 回填。`isCurrent` 判定「结果回来时 uid 是否仍是当前操作对象」，
 *  异步期间用户切了数据源/换了核对行就丢弃结果，避免把 A 的提示词写进 B 的框。 */
async function rerollCore(uid: string, isCurrent: () => boolean) {
  // 与 applyTemplate 的 templateSeq 同理：切模板改的只是 templateId，uid 守卫看不出来。
  // 捕获发起时的模板，回来后连同 uid 一起校验，旧模板结果不再覆盖新模板正文。
  const templateId = imageaiStore.templateId;
  try {
    if (!imageaiStore.config) await loadImageState();
    if (!isCurrent() || imageaiStore.templateId !== templateId) return;
    const rendered = await api.previewPrompt(uid, templateId);
    if (!isCurrent() || imageaiStore.templateId !== templateId) return;
    // 缺占位符时保留框内原文，不用半截文本覆盖用户的编辑（generate 会显式抛错，重掷是后台行为，静默跳过）。
    if (rendered.missing.length > 0) return;
    imageaiStore.prompt = rendered.text;
    imageaiStore.promptDefaults = rendered.defaulted;
    imageaiStore.hairColorCode = rendered.hairColorCode ?? null;
    imageaiStore.promptDirty = false;
  } catch {
    // 组装失败不打断选人/核对流程
  }
}

/** 换数据源球员后的重掷：守卫口径就是「结果回来时数据源还是不是他」。 */
async function assembleForSource(uid: string) {
  await rerollCore(uid, () => imageaiStore.sourcePlayer?.uid === uid);
}

/** 借用态重掷：按被核对队列行的球员重新组装提示词。
 *  队列里没有「数据源球员」这一说，故守卫看的是「借用的还是不是这一条」。 */
export async function rerollBorrowed(uid: string) {
  await rerollCore(uid, () => {
    if (!imageaiStore.queueBorrowing) return false;
    const id = imageaiStore.queueSelectedId;
    return imageaiStore.queue.find((e) => e.id === id)?.uid === uid;
  });
}

export function clearSourcePlayer() {
  imageaiStore.sourcePlayer = null;
  imageaiStore.hairColorCode = null;
}

/** 手动重掷：按当前数据源重新组装一版提示词回填输入框（含新一轮随机细节），覆盖框内手改。
 *  无数据源时空操作——纯模板渲染是确定性的默认值填充，没有可重掷的随机量。 */
export function rerollPrompt() {
  const sp = imageaiStore.sourcePlayer;
  if (sp) void assembleForSource(sp.uid);
}

/** meta（同参重生）：结果卡传入该图记录的 {size, seed} 按原参重出；不传（CTA/重试）用工作台当前值。 */
export async function generate(meta?: { size?: string; seed?: string }) {
  if (!imageaiStore.model) throw new Error(t.gen.needModel);
  imageaiStore.generating = true;
  try {
    // 组装口径：有数据源且框内未被手工改过 → 后端重新组装（重掷随机细节）后回填；
    // 其余情况一律以框内文本为准——用户的修改不被模板原文覆盖，这就是「所见即所发」。
    const sp = imageaiStore.sourcePlayer;
    const reroll = !!sp && !imageaiStore.promptDirty;
    const rendered = reroll
      ? await api.previewPrompt(sp.uid, imageaiStore.templateId)
      : await api.renderPrompt(imageaiStore.prompt);
    if (rendered.missing.length > 0) throw new Error(t.gen.missingPlaceholders(rendered.missing));
    imageaiStore.prompt = rendered.text; // 回填：框内文本与实发一致
    imageaiStore.promptDefaults = rendered.defaulted;
    // 发色未知时后端组装挑中的发色码：随本次生成请求下发（不要落点阶段再挑一次）。
    // - 本轮重掷：用刚组装返回的码；
    // - 手改过但仍有数据源：提示词文本仍源自上一次组装，保留那次挑中的码；
    // - 无数据源（纯手填模板）：没有任何发色码，置空。
    if (reroll) imageaiStore.hairColorCode = rendered.hairColorCode ?? null;
    else if (!sp) imageaiStore.hairColorCode = null;
    imageaiStore.promptDirty = false;
    const caps = imageaiStore.modelInfo?.capabilities;
    // 同参重生：meta 提供原图尺寸/Seed（'' = 随机）；不传则用工作台当前值。
    const size = meta?.size || imageaiStore.size;
    const seedRaw = meta ? meta.seed ?? '' : imageaiStore.seed;
    const seedNum = parseSeed(seedRaw); // 无效输入按随机处理，结果卡展示的也是实际生效值
    const usedSeed = seedNum === null ? '' : String(seedNum);
    // 人员信息只进日志与记录（适配器不发送）：名单里查不到就留空，不影响生成。
    const rec = sp
      ? (await api.queryPlayersByUids([sp.uid]).catch(() => []))[0] ?? null
      : null;
    const res = await api.generateImage({
      providerId: imageaiStore.providerId,
      model: imageaiStore.model,
      prompt: rendered.text,
      negativePrompt: imageaiStore.negative,
      // 数据源球员身份与模板 id 随请求带入：后端据此写画廊记录（无数据源时为空）。
      uid: imageaiStore.sourcePlayer?.uid ?? null,
      name: imageaiStore.sourcePlayer?.name ?? null,
      nationality: rec?.primaryNat?.trim() || null,
      club: rec?.detailed?.club?.trim() || null,
      templateId: imageaiStore.templateId,
      hairColorCode: imageaiStore.hairColorCode,
      size,
      n: imageaiStore.n,
      quality: imageaiStore.quality === 'auto' ? null : imageaiStore.quality,
      seed: seedNum,
      // 采样步数 / 引导系数仅在该模型声明支持时携带（后端按同一能力集再门控一遍）。
      steps: caps?.supportsSteps ? parseSteps(imageaiStore.steps) : null,
      guidance: caps?.supportsGuidance ? parseGuidance(imageaiStore.guidance) : null,
      // 百炼开关仅当前模型声明支持时才带值，否则传 null（后端按同一能力集再门控一遍）。
      promptExtend: caps?.supportsPromptExtend ? imageaiStore.promptExtend : null,
      watermark: caps?.supportsWatermark ? imageaiStore.watermark : null,
      promptExtendMode: caps?.supportsPromptExtendMode ? imageaiStore.promptExtendMode : null,
      enableThinking: caps?.supportsEnableThinking ? imageaiStore.enableThinking : null,
      // 输出格式仅在该模型声明可设时带值（火山 4.5/4.0 不吃该参数，后端按同一能力位再门控一遍）。
      outputFormat: caps?.supportsOutputFormat ? imageaiStore.outputFormat : null,
      // 仅当模型支持异步且用户选了异步才传 'async'；否则传 null（后端默认同步）。
      callMode: caps?.supportsAsync && imageaiStore.callMode === 'async' ? 'async' : null,
    });
    // 实发参数快照随结果记录（结果卡展示 + 同参重生的入参来源）。
    const used = { size, seed: usedSeed };
    const imgs: GeneratedImage[] = [];
    for (const im of res.images) {
      imgs.push({
        id: im.id,
        path: im.path,
        url: await loadImageBlobUrl(im.path),
        ...used,
        // 身份随结果落到图上（与请求里的 uid/name 同源）：画廊卡保存时不必再问工作台此刻选了谁。
        uid: sp?.uid ?? null,
        name: sp?.name ?? null,
      });
    }
    imageaiStore.results = [...imgs, ...imageaiStore.results];
  } finally {
    imageaiStore.generating = false;
  }
}

export function removeResult(id: string) {
  const hit = imageaiStore.results.find((r) => r.id === id);
  if (hit) URL.revokeObjectURL(hit.url);
  imageaiStore.results = imageaiStore.results.filter((r) => r.id !== id);
}

/** 清空全部结果（blob URL 逐个回收）。 */
export function clearResults() {
  for (const r of imageaiStore.results) URL.revokeObjectURL(r.url);
  imageaiStore.results = [];
}

// ===================== 结果卡「保存并替换」 ==========================================================================

/** 决定「保存给谁」：显式传入的 uid（这张图自己的球员，见 GeneratedImage.uid）优先，
 *  其次才是工作台当前数据源。已有的画廊卡带着自己的 uid，故保存不再要求先手选球员。
 *  刻意**不改写** sourcePlayer：保存一张旧图不该把工作台的选人改掉。 */
function saveTargetUid(uid?: string | null): string {
  const target = uid || imageaiStore.sourcePlayer?.uid;
  if (!target) throw new Error(t.gen.saveReplace.needSource);
  return target;
}

/** 把生成图写为**该图所属球员**的新头像：后端复制到 <头像包>/_generated/<池>/ 并复用单人换脸全链。
 *  relTarget 是弹窗里确认过的相对路径（相对 `_generated`）；省略则按球员所属池自动落点。
 *  uid 省略时回落到工作台数据源；两者都没有才抛 needSource（UI 已禁用按钮，这里再拦一道）。
 *  name 仅供调用方拼提示文案，落盘与替换链路都不需要它。
 *  备份开关读 appStore.saveBackup（与单人替换同口径）。 */
export async function saveAndReplace(
  imageId: string,
  relTarget?: string,
  uid?: string | null,
  name?: string | null,
  // 弹窗里确认过的写入参数：备份开关可当场改（默认取全局开关）；
  // profile/group 是确认时的作用域，后端在写锁内比对，防止「看着 A 写进 B」。
  opts?: { backup?: boolean; profile?: string; group?: string },
) {
  return api.saveAndReplace(
    imageId,
    saveTargetUid(uid),
    opts?.backup ?? appStore.saveBackup,
    relTarget,
    opts?.profile,
    opts?.group,
  );
}

/** 取「保存并替换」的默认落点（池 + 命名模板，后端已避让），供弹窗预填与展示。
 *  uid 口径与 saveAndReplace 完全一致（显式传入优先，否则回落数据源）。 */
export async function previewSaveTarget(uid?: string | null, imageId?: string | null) {
  return api.previewSaveTarget(saveTargetUid(uid), imageId ?? null);
}

// ===================== 批量生成队列 ==================================================================================

/** 提交加入队列的行数据（名单预览当前页勾选的球员）。 */
export interface PlayerRow { uid: string; name: string; }

/** 组装队列条目：其余参数取工作台当前值；id 留空由后端补发，status 复位为 queued。
 *  提示词**逐球员**按模板组装（各带一份自己的随机细节）——批量不读输入框，
 *  框内编辑只对单张生效，否则一行文本无法体现每名球员各自的变量。 */
export async function buildQueueEntries(rows: ReadonlyArray<PlayerRow>): Promise<QueueEntry[]> {
  if (!imageaiStore.model) throw new Error(t.gen.needModel);
  const entries: QueueEntry[] = [];
  const caps = imageaiStore.modelInfo?.capabilities;
  for (const r of rows) {
    // 渲染失败/缺占位符即整批失败：与单张 generate 口径一致（missing 不得原文送进 API）。
    const rendered = await api.previewPrompt(r.uid, imageaiStore.templateId);
    if (rendered.missing.length > 0) throw new Error(t.gen.missingPlaceholders(rendered.missing));
    entries.push({
      id: '',
      uid: r.uid,
      name: r.name,
      req: {
        providerId: imageaiStore.providerId,
        model: imageaiStore.model,
        prompt: rendered.text,
        negativePrompt: imageaiStore.negative,
        size: imageaiStore.size,
        n: imageaiStore.n,
        quality: imageaiStore.quality === 'auto' ? null : imageaiStore.quality,
        seed: parseSeed(imageaiStore.seed),
        steps: caps?.supportsSteps ? parseSteps(imageaiStore.steps) : null,
        guidance: caps?.supportsGuidance ? parseGuidance(imageaiStore.guidance) : null,
        uid: r.uid,
        name: r.name,
        templateId: imageaiStore.templateId,
        // 逐行带上本行提示词渲染时随机挑中的发色码（发色未知时）：队列落盘沿用同一个码。
        hairColorCode: rendered.hairColorCode ?? null,
        promptExtend: caps?.supportsPromptExtend ? imageaiStore.promptExtend : null,
        watermark: caps?.supportsWatermark ? imageaiStore.watermark : null,
        promptExtendMode: caps?.supportsPromptExtendMode ? imageaiStore.promptExtendMode : null,
        enableThinking: caps?.supportsEnableThinking ? imageaiStore.enableThinking : null,
        // 输出格式仅在该模型声明可设时带值；否则传 null（后端按同一能力位再门控一遍）。
        outputFormat: caps?.supportsOutputFormat ? imageaiStore.outputFormat : null,
        // 仅当模型支持异步且用户选了异步才传 'async'；否则传 null（后端默认同步）。
        callMode: caps?.supportsAsync && imageaiStore.callMode === 'async' ? 'async' : null,
      },
      status: 'queued',
      images: [],
      error: '',
      errorKind: null,
    });
  }
  // 人员信息（国籍/俱乐部）随请求带入：**只进日志与记录**，适配器不发送。
  // 批量查一次即可（名单未就绪时失败即忽略，日志里只是少两个字段）。
  const recs = await api.queryPlayersByUids([...new Set(rows.map((r) => r.uid))]).catch(() => []);
  const byUid = new Map(recs.map((r) => [r.uid, r]));
  for (const e of entries) {
    const rec = byUid.get(e.uid);
    e.req.nationality = rec?.primaryNat?.trim() || null;
    e.req.club = rec?.detailed?.club?.trim() || null;
  }
  return entries;
}

/** 已采集过的图 id（含正在读 blob 的、读失败的、以及用户后来移除/清空的）。
 *  采集是异步的，而快照会被反复整份替换（进度事件 120ms 节流刷新）——同一份成功条目会重复送进来，
 *  靠它保证一张图只进画廊一次，也避免用户移除后下一份快照又把它捡回来。 */
const harvestedIds = new Set<string>();

/** 把快照里已成功条目的图片前置进本会话画廊（results）。
 *  队列条目的 images 本就带 id/path，逐张读 blob 即可，不必等后端写记录再整表拉一遍。
 *  逐张独立成败：一张读失败只跳过它自己，不抛错、不拖累同批（setQueue 是同步出口，
 *  未处理的 rejection 会直接冒到控制台/上层）。 */
function harvestQueueImages(entries: QueueEntry[]) {
  const known = new Set<string>(harvestedIds);
  for (const r of imageaiStore.results) known.add(r.id);
  for (const r of imageaiStore.records) known.add(r.id);
  const pending: GeneratedImage[] = [];
  for (const e of entries) {
    if (e.status !== 'success') continue;
    for (const im of e.images ?? []) {
      if (!im?.id || !im.path || known.has(im.id)) continue;
      known.add(im.id);
      harvestedIds.add(im.id); // 先占位：同一 id 的第二次采集在 blob 读回前就被挡下
      pending.push({
        id: im.id,
        path: im.path,
        url: '',
        size: e.req.size,
        // 与单张 generate 的记录口径一致：随机（null）留空，有效 seed 字符串化供结果卡展示/同参重生
        seed: e.req.seed != null ? String(e.req.seed) : null,
        // 身份取条目自己的：队列里每行就是一名球员，这张图也只能保存回他
        uid: e.uid ?? null,
        name: e.name ?? null,
      });
    }
  }
  if (pending.length === 0) return;
  void Promise.all(
    pending.map(async (img) => {
      try {
        img.url = await loadImageBlobUrl(img.path);
        // 前置：最新读回的那张排在最前，与单张 generate 的插入方向一致
        imageaiStore.results = [img, ...imageaiStore.results];
      } catch {
        // 读不出字节就不进画廊：空框没有信息量。id 仍留在 harvestedIds 里，不再反复重读同一张。
      }
    }),
  ).catch(() => {
    // 理论上进不到这里（逐张已各自兜住），留一道防线：collect 的异常绝不冒给同步调用方。
  });
}

/** 快照唯一写入方：整份替换本地镜像并派生 queueRunning。挂载时 query 一次即能同步错过的现状。
 *  每次快照都顺带做一次增量采集：队列每完成一条都会经这里刷新，画廊因此「跑一张进一张」，
 *  不必等整批收尾（见 harvestQueueImages）。 */
export function setQueue(entries: QueueEntry[]) {
  imageaiStore.queue = entries;
  imageaiStore.queueRunning = entries.some((e) => e.status === 'running');
  // 快照里已无 running：说明取消（或自然收尾）已经落地，过渡态该收了。
  if (!imageaiStore.queueRunning) imageaiStore.queueCancelling = false;
  harvestQueueImages(entries);
}

/** 组装并入队，返回本次提交条数；后端全量快照写回 store。 */
export async function enqueuePlayers(rows: ReadonlyArray<PlayerRow>): Promise<number> {
  // 名单预览位于存档/替换工作台，用户可能从未打开过 AI 台：此时 config 尚未水合、model 还是初值 ''，
  // 入队前按需拉一次后端持久化配置，让默认服务商/模型生效。
  if (!imageaiStore.config) await loadImageState();
  const entries = await buildQueueEntries(rows);
  setQueue(await api.addToQueue(entries));
  return entries.length;
}

/** 批次 id 序号（模块内递增）：与时间戳拼成不重复的关联 id。 */
let queueBatchSeq = 0;
/** 生成新的批次 id。前端先生成并记录，再随启动传给后端：
 *  这样「新一轮开始」瞬间旧批事件就会被丢弃；若等后端返回 id，返回前的旧事件仍会漏进来。 */
function nextQueueBatchId(): string {
  queueBatchSeq += 1;
  return `${Date.now().toString(36)}-${queueBatchSeq}`;
}

/** 启动批量生成。`ids` 只跑这些条目（按勾选启动），省略即跑全部排队条目。
 *  后端校验失败（缺 Key/重入）会抛错；成功则乐观置 running。
 *  【全自动 = 收尾整批替换】autoReplace 与备份开关随启动交给后端，作用域（档/组）也由后端
 *  在这一刻固化：收尾后**一次**写盘（一轮改写 + 一份备份，不再逐张走「保存并替换」），
 *  运行中切档/切组不影响本批；结果经 gen:queue:autoreplace 汇总推送（见 initQueueListeners）。 */
/** 启动请求在途标志：同一轮渲染里连点「启动」会发出两条 start_queue，
 *  第二次失败还会把前一次写入的 queueBatchId 清成 null。命令返回前的重入一律拒绝。 */
let queueStarting = false;

export async function queueStart(ids?: string[]) {
  // 【重入保护】只挡「启动请求在途」：连点两次时第二次必须等第一次返回；
  // 不依据 queueRunning 镜像判断，镜像可能滞后于后端，也会挡住有意重启下一批的合法路径。
  if (queueStarting) throw new Error(t.gen.queue.alreadyRunning);
  queueStarting = true;
  // 记下调用前的批次 id：失败时要「恢复」而不是「置空」——若上一批仍在跑，置空会切断它
  // 收尾事件（两者都按 batchId 比对）与本界面的关联，写盘态再也解不开。
  const prevBatchId = imageaiStore.queueBatchId;
  // 乐观清空前的展示态也要留底：启动失败若不还原，「写盘中」护栏（writeBusy）会凭空变假，
  // 上一次自动替换的汇总/摘要也会被清掉。
  const prevRunning = imageaiStore.queueRunning;
  const prevFinished = imageaiStore.queueFinished;
  const prevAutoReplace = imageaiStore.queueAutoReplace;
  const prevAutoReplacing = imageaiStore.queueAutoReplacing;
  const prevCancelling = imageaiStore.queueCancelling;
  // 先换批次 id 再清状态：旧批的 start/汇总事件从此 id 不匹配，不会污染新批界面。
  const batchId = nextQueueBatchId();
  imageaiStore.queueBatchId = batchId;
  imageaiStore.queueFinished = null; // 新一批开始：收起上一次收尾摘要
  imageaiStore.queueAutoReplace = null; // 上一次的自动替换汇总一并收起
  imageaiStore.queueAutoReplacing = false; // 上一轮的「正在写入」态不得带进新一批
  imageaiStore.queueCancelling = false; // 上一轮的取消过渡态不得带进新一批
  imageaiStore.queueRunning = true; // 在 await 前置位，极快完成的事件也不会被迟到的 resolve 覆盖
  try {
    await api.startQueue(ids, imageaiStore.queueAutoConfirm, appStore.saveBackup, batchId);
  } catch (e) {
    // 启动失败：把 await 前动过的状态整体还原。仍只在「本次还持有这个 id」时还原——
    // 期间若已有更新的一批写好 id，说明本次已被取代，不能拿旧值盖掉新批。
    if (imageaiStore.queueBatchId === batchId) {
      imageaiStore.queueBatchId = prevBatchId;
      imageaiStore.queueRunning = prevRunning;
      imageaiStore.queueFinished = prevFinished;
      imageaiStore.queueAutoReplace = prevAutoReplace;
      imageaiStore.queueAutoReplacing = prevAutoReplacing;
      imageaiStore.queueCancelling = prevCancelling;
    }
    throw e;
  } finally {
    queueStarting = false;
  }
}

/** 逐条确认后的参数写回后端队列：后端只改排队中的条目，返回的全量快照整份替换本地镜像。
 *  参数合法性不在这里校验——后端会在队列执行到该条目时校验。 */
export async function queueApplyEdits(edits: { id: string; req: GenRequest }[]) {
  setQueue(await api.updateQueueEntries(edits));
}

// ===================== 手动确认：把工作台原表单「借」给一条队列行 ====================================================
// 复核一条队列任务的参数必须用**工作台那套表单**（同一批控件、同一套交互），不为它另画一份输入框。
// 故选中行时把该行参数灌进本 store 的表单字段，用户就在原表单里改；点「确认」按既有映射写回队列。
//
// 【语义（刻意取舍，不是漏做——别当 bug 修）】
// - 切行 = 直接覆盖：上一行没点过「确认」的修改随覆盖丢弃，不做快照备份、不做逐字段还原。
// - 退出选中（切全自动 / 队列开跑 / 该行消失）= 不回滚：表单停在最后一条的参数上，
//   用户原来的工作台编辑不会自己回来——要恢复就自己改回去。
// - 确认后再改：工作台卡的冒泡 input/change 清掉已确认标记（绿退橙，实现见 GenSettingsCard
//   的 onCardEdited）；再点一次「确认」才会把新值写回后端。

/**
 * 把一条队列行借给工作台表单：把该行参数直接灌进表单字段（覆盖现值，不留备份）。
 * id 为空 / 条目已不在队列 / 条目非排队中 → 清选中、退出借用态，返回 false。
 * @returns 是否真的进入了借用态；false = 调用方要提示用户（见下「能力位未知」）。
 */
export function queueBorrowForm(id: string | null): boolean {
  const entry = id ? imageaiStore.queue.find((e) => e.id === id) ?? null : null;
  if (!entry || entry.status !== 'queued') {
    imageaiStore.queueSelectedId = null;
    imageaiStore.queueBorrowing = false;
    return false;
  }
  // 前置检查：该行的服务商/模型还认得出来吗？条目入队后配置可能被删改（换 id、删模型），
  // 此时 modelInfo 为 null，queueFormRequest 里所有 `caps?.supportsXxx ? … : null` 会退化成 null——
  // **能力位未知不能按「不支持」处理**：那样一进借用就判脏，确认回去等于把 steps/guidance/
  // 改写/水印/输出格式这些参数静默清空。用户虽可在借用期把模型换掉自救，但那样这一行的
  // 参数已被整体改写（等于借着一份坏值重新组装），不如直接拒绝借用、让他在队列里先修配置。
  // 故宁可不借：与 modelInfo 的兜底同口径（有明细行、或等于服务商默认模型的通用档都算认得）。
  const provider = imageaiStore.config?.providers.find((p) => p.id === entry.req.providerId);
  const modelOk =
    (provider?.models.some((m) => m.model === entry.req.model) ?? false) ||
    provider?.defaultModel === entry.req.model;
  if (!provider || !modelOk) {
    imageaiStore.queueSelectedId = null;
    imageaiStore.queueBorrowing = false;
    return false;
  }
  imageaiStore.queueBorrowing = true;
  const req = entry.req;
  imageaiStore.providerId = req.providerId;
  imageaiStore.model = req.model;
  imageaiStore.templateId = req.templateId ?? 'default';
  imageaiStore.prompt = req.prompt;
  // 该行文本已定稿：标 dirty 让「重掷」不再用后端组装结果覆盖它。
  imageaiStore.hairColorCode = req.hairColorCode ?? null;
  imageaiStore.promptDirty = true;
  imageaiStore.promptDefaults = []; // 借用行自带文本，上一轮的「默认值兜底」提示不再对应它
  imageaiStore.negative = req.negativePrompt;
  imageaiStore.size = req.size;
  imageaiStore.n = req.n;
  imageaiStore.quality = req.quality ?? 'auto';
  imageaiStore.seed = req.seed != null ? String(req.seed) : '';
  imageaiStore.steps = req.steps != null ? String(req.steps) : '';
  imageaiStore.guidance = req.guidance != null ? String(req.guidance) : '';
  imageaiStore.callMode = req.callMode === 'async' ? 'async' : 'sync';
  imageaiStore.promptExtend = req.promptExtend ?? true;
  imageaiStore.watermark = req.watermark ?? false;
  imageaiStore.enableThinking = req.enableThinking ?? true;
  imageaiStore.promptExtendMode = req.promptExtendMode ?? 'direct';
  imageaiStore.outputFormat = req.outputFormat === 'jpeg' ? 'jpeg' : 'png';
  imageaiStore.queueSelectedId = entry.id;
  return true;
}

/**
 * 按**当前工作台表单**组装一条 GenRequest（借用中才有效，否则 null）。
 * 映射规则与 buildQueueEntries 逐项一致：两处口径不同会让「单条确认」与「入队」发出不同参数。
 * 不含 uid/name/nationality/club（身份字段，表单没有，由调用方从条目续上）。
 * templateId 也不在这里返回：它是「这段文本出自哪个模板」的来源标记，由 queueConfirmEntry 取表单值补上。
 * caps 取当前 modelInfo——借用时 provider/model 已切到该行，故它就是该行的能力位。
 */
export function queueFormRequest(): GenRequest | null {
  if (!imageaiStore.queueBorrowing) return null;
  const caps = imageaiStore.modelInfo?.capabilities;
  return {
    providerId: imageaiStore.providerId,
    model: imageaiStore.model,
    prompt: imageaiStore.prompt,
    negativePrompt: imageaiStore.negative,
    size: imageaiStore.size,
    n: imageaiStore.n,
    quality: imageaiStore.quality === 'auto' ? null : imageaiStore.quality,
    seed: parseSeed(imageaiStore.seed),
    steps: caps?.supportsSteps ? parseSteps(imageaiStore.steps) : null,
    guidance: caps?.supportsGuidance ? parseGuidance(imageaiStore.guidance) : null,
    hairColorCode: imageaiStore.hairColorCode,
    promptExtend: caps?.supportsPromptExtend ? imageaiStore.promptExtend : null,
    watermark: caps?.supportsWatermark ? imageaiStore.watermark : null,
    promptExtendMode: caps?.supportsPromptExtendMode ? imageaiStore.promptExtendMode : null,
    enableThinking: caps?.supportsEnableThinking ? imageaiStore.enableThinking : null,
    outputFormat: caps?.supportsOutputFormat ? imageaiStore.outputFormat : null,
    // 仅当模型支持异步且用户选了异步才传 'async'；否则传 null（后端默认同步）。
    callMode: caps?.supportsAsync && imageaiStore.callMode === 'async' ? 'async' : null,
  };
}

/** 选中一条队列行来核对参数：把该行借给工作台表单（见 queueBorrowForm）。
 *  传 null 或该 id 已不在队列里（快照刷新把它刷掉了）视为清空选中。
 *  @returns 借用是否成功；false 时调用方要提示「该行的服务商/模型已不在配置里」。 */
export function queueSelectEntry(id: string | null): boolean {
  return queueBorrowForm(id);
}

/** 清空选中行（**只清光标，不回滚表单**：见本节开头的语义说明）。切回自动模式、队列开跑、
 *  被选中的条目已消失时都要收口，否则右侧工作台会一直标着一条不再需要核对的参数。 */
export function queueClearSelection() {
  imageaiStore.queueSelectedId = null;
  imageaiStore.queueBorrowing = false;
}

/** 确认一条：把工作台表单组装的参数写回后端队列（快照整份替换）后打上已确认标记。
 *  表单只在「这一条正是被借用的那条」时生效——否则用户可能改了 A 却确认 B，写回的是 B 的旧参数。
 *  身份字段（uid/name/国籍/俱乐部）从条目续上：表单不含这些，也不该被改动。
 *  模板 id 却取**当前表单值**：借用期间模板选择器仍可用，换模板会把提示词重渲染成新模板的产出，
 *  此时若仍写回条目的旧 templateId，画廊记录会记错「这段文本来自哪个模板」。
 *  失败（IPC/锁等异常）原样抛给调用方展示；参数合法性不在这里判——队列执行到该条目时校验。 */
export async function queueConfirmEntry(id: string): Promise<void> {
  const entry = imageaiStore.queue.find((e) => e.id === id);
  if (!entry) return;
  const form = imageaiStore.queueSelectedId === id ? queueFormRequest() : null;
  const req: GenRequest = form
    ? {
        ...form,
        uid: entry.req.uid ?? null,
        name: entry.req.name ?? null,
        // 国籍/俱乐部沿用入队那一刻查名单记下的值，不在这里重查：确认的对象是「这条已入队任务」，
        // 它当初是按那份名单资料组装的；重查会把名单后来的变更混进一条早已定稿的任务里。
        // （buildQueueEntries 入队时查名单是另一回事——那是首次组装，与「复核既有任务」刻意不同口径。）
        nationality: entry.req.nationality ?? null,
        club: entry.req.club ?? null,
        templateId: imageaiStore.templateId,
      }
    : entry.req;
  await queueApplyEdits([{ id, req }]);
  imageaiStore.queueConfirmedIds[id] = true;
}

/** 本次要启动的 id 里还没确认的那些（顺序按 entries，便于「还有 N 条未确认」之外再定位到具体行）。
 *  不在这批 ids 里、或已不在队列里的 id 都不参与——启动判据只看真的要跑的那几条。 */
export function queuePendingConfirmIds(entries: QueueEntry[], ids: string[]): string[] {
  const wanted = new Set(ids);
  return entries
    .filter((e) => wanted.has(e.id) && !imageaiStore.queueConfirmedIds[e.id])
    .map((e) => e.id);
}

/** 请求取消：只置令牌，后端在「尚未提交」的检查点收手（见 QueueState.cancel 的取消口径）。 *  成功后进入「取消中」过渡态——按钮与状态文案据此切换，直到收尾事件或快照里无 running。 */
export async function queueCancel() {
  // 先置位再 await：`gen:queue:finished` 可能先到（handler 会把标志写 false），若反过来写就会
  // 把 false 覆盖回 true，此后不再有事件 → 按钮永久 disabled、提示常驻。
  imageaiStore.queueCancelling = true;
  try {
    // 后端把「未提交」的条目当场标成已取消并回传快照：直接套用，界面立刻变「已取消」，
    // 不必等执行中那条收尾时才有事件触发刷新。
    setQueue(await api.cancelQueue());
  } catch (e) {
    imageaiStore.queueCancelling = false; // 请求没成功：收回过渡态，让用户可以重试
    throw e;
  }
}

/** 本次要启动的条目 id：**有勾选只取勾选的排队条目，一条都没勾才取全部排队条目**
 *  （从名单「加入队列」后直接启动是主路径，不该强迫用户先勾选）。
 *  勾选里的非排队条目（成功/失败）不参与启动——那种选择只对「查看单人/移除」有意义。 */
export function queueStartIds(
  entries: QueueEntry[],
  picked: Record<string, boolean>,
): string[] {
  const queued = entries.filter((e) => e.status === "queued");
  const pickedQueued = queued.filter((e) => picked[e.id]).map((e) => e.id);
  return pickedQueued.length > 0 ? pickedQueued : queued.map((e) => e.id);
}

/** 队列里正在跑的那条（生产串行，至多一条）；没有则 null。
 *  单人卡与生图工作台据此切成「这条任务」的只读视图——用户不必再猜现在在跑谁、发的是什么。 */
export function runningQueueEntry(): QueueEntry | null {
  const byStatus = imageaiStore.queue.find((e) => e.status === "running");
  if (byStatus) return byStatus;
  // 快照刷新是 120ms 节流（trailing），换条瞬间还没落地：进度事件先到且带 entryId，
  // 用它立刻定位「现在跑的是哪条」，卡片与只读视图才不会滞后一整拍。
  const p = imageaiStore.queueProgress;
  if (p?.status === "running" && p.entryId) {
    return imageaiStore.queue.find((e) => e.id === p.entryId) ?? null;
  }
  return null;
}

/** 一条队列任务的生成配置摘要：服务商/模型 · 尺寸 · N 张 · 非空参数（未设置的项不占位）。
 *  只读展示用，判据与入队时的请求同源（直接读条目自带的 req）。 */
export function queueEntryConfig(e: QueueEntry): string {
  const r = e.req;
  return [
    `${r.providerId}/${r.model}`,
    r.size,
    r.n ? `${r.n} 张` : "",
    r.quality ? `quality ${r.quality}` : "",
    r.seed != null ? `seed ${r.seed}` : "",
    r.steps != null ? `steps ${r.steps}` : "",
    r.guidance != null ? `guidance ${r.guidance}` : "",
    r.callMode === "async" ? "async" : "",
    r.outputFormat === "jpeg" ? "jpeg" : "",
  ]
    .filter(Boolean)
    .join(" · ");
}

/** 队列行的状态徽标类别。**已取消与失败必须分开**：两者数据上都是 status=failed，
 *  靠 errorKind=cancelled 区分——那是用户自己按的取消，不是跑挂了，文案与配色都不能共用。
 *  抽成纯函数是为了让这条判据只有一份并有单测兜底（组件只管取词与上色）。 */
export function queueBadgeKey(e: QueueEntry): QueueStatus | "cancelled" {
  return e.status === "failed" && e.errorKind === "cancelled" ? "cancelled" : e.status;
}

export function queueRemove(ids: string[]) {
  return api.removeFromQueue(ids).then(setQueue);
}

/** 是否给失败条目提供「重试本条」手动入口：网络/限流/服务商/内部错误、或旧快照未标注类别时为真；
 *  鉴权/参数/配置/内容审核/取消无意义（须先修配置或改提示词）。
 * 【与后端 GenError.retryable 的职责分工】二者判据不同、各有用途，**不要互相替换**：
 *  - 后端 `retryable` 是**自动重试**判据（队列执行期对同一请求自动再试）；
 *  - 本函数是**是否展示手动入口**的判据——对 provider/internal 类错误，即使后端不自动重试，
 *    让用户手动再试一次也始终合理。 */
export function isRetryableErrorKind(kind?: GenErrorKind | null): boolean {
  if (!kind) return true;
  return kind === 'network' || kind === 'rate_limited' || kind === 'provider' || kind === 'internal';
}

/** 单条重试：移除旧条目、用原参入一条新任务（id 由后端补发）；仅队列未运行时允许。
 *  【不是原子操作】remove 与 add 是两条命令：add 失败时旧条目已被删掉，若不补偿，界面上这条
 *  「重试」会凭空消失。失败时先把本地镜像恢复成调用前，再按后端现状对齐一次。 */
export async function queueRetry(entry: QueueEntry) {
  const before = imageaiStore.queue;
  const fresh: QueueEntry = {
    ...entry,
    id: '',
    status: 'queued',
    images: [],
    error: '',
    errorKind: null,
    attempts: 0, // 全新任务：旧条目的尝试次数不得带入（后端 add 也会复位，这里显式对齐）
  };
  try {
    setQueue(await api.removeFromQueue([entry.id]));
    setQueue(await api.addToQueue([fresh]));
  } catch (e) {
    imageaiStore.queue = before; // 先恢复界面，不让条目凭空消失
    void queueQuery().catch(queueErrorHandler); // 再以服务端为准对齐（旧条目确实已被删）
    throw e;
  }
}

/** 是否展示「已重试 N 次」徽标：`attempts` 为总尝试次数（入队未跑为 0、首发为 1），
 *  仅 >1（即确实重试过）才显示。抽成纯函数以便单测（组件模板不便断言）。 */
export function shouldShowRetriedBadge(attempts?: number | null): boolean {
  return (attempts ?? 0) > 1;
}

/** 阶段事件应归属的条目 id：优先 entryId（同一球员重复入队时 uid 会重复、id 唯一），
 *  缺省回落到 uid（兼容不带该字段的旧事件）。抽成纯函数以便单测。 */
export function stageOwnerId(progress: Pick<QueueProgress, 'entryId' | 'uid'>): string {
  return progress.entryId ?? progress.uid;
}

export function queueQuery() {
  return api.queryQueue().then(setQueue);
}

// ===================== 队列事件订阅（进程级） ========================================================================
// 订阅曾挂在 QueueDock 的 onMount：切走 AI 台期间事件全错过，queueRunning 卡在 true。
// 现与 app.svelte.ts 的 initListeners 同口径：App 挂载调用一次，内部防重复，存活到进程结束。

let queueListenersInited = false;
/** 初始化承诺：并发调用共享同一次订阅，失败后清空以便重试。 */
let queueInitPromise: Promise<void> | null = null;
/** 后台刷新/订阅出错的出口：store 不碰 UI，弹窗由 App 注入。 */
let queueErrorHandler: (e: unknown) => void = () => {};

/** 进度事件节流：每条任务开始/收尾都 emit，120ms trailing 合并同一瞬间的连续事件。 */
const QUEUE_REFRESH_THROTTLE_MS = 120;
let queueRefreshTimer: ReturnType<typeof setTimeout> | null = null;
function scheduleQueueRefresh() {
  if (queueRefreshTimer) return;
  queueRefreshTimer = setTimeout(() => {
    queueRefreshTimer = null;
    void queueQuery().catch(queueErrorHandler);
  }, QUEUE_REFRESH_THROTTLE_MS);
}

/** 订阅队列进度/收尾事件（App 挂载时调用一次）。
 *  【先订阅再回填】启动即 query 一次的全量快照改在订阅建立之后：查询窗口内的 progress/finished
 *  已直接入账镜像，随后的快照只是同源幂等覆盖，不存在丢事件窗口。QueueDock 未挂载也能同步队列现状。
 *  【失败可重试】任一 listen 失败会撤掉已建立的订阅再抛错，由 App 侧提示；下次挂载可重新订阅，
 *  不会留下「部分订阅」状态。 */
export function initQueueListeners(onError: (e: unknown) => void): Promise<void> {
  if (queueListenersInited) return Promise.resolve();
  if (queueInitPromise) return queueInitPromise;
  queueErrorHandler = onError;
  queueInitPromise = (async () => {
    const unlisteners: UnlistenFn[] = [];
    try {
      unlisteners.push(
        await listen<QueueProgress>('gen:queue:progress', (e) => {
          imageaiStore.queueProgress = e.payload;
          if (e.payload.status === 'running') imageaiStore.queueRunning = true;
          scheduleQueueRefresh();
        }),
      );
      unlisteners.push(
        await listen<QueueFinished>('gen:queue:finished', (e) => {
          // 上一批迟到的收尾：手上持有当前批次 id 且不匹配就整体丢弃，免得清掉新批运行态/摘要。
          // queueBatchId 为空（前端刚重启、后端旧批仍在收尾）时收下：清掉残留态比卡「运行中」安全。
          if (imageaiStore.queueBatchId && e.payload.batchId !== imageaiStore.queueBatchId) return;
          imageaiStore.queueFinished = e.payload;
          imageaiStore.queueRunning = false;
          // 收尾即「取消中」结束：此时不可能还有在跑条目。
          imageaiStore.queueCancelling = false;
          // 立即拉全量快照并撤掉挂起的节流查询，免得 120ms 后再打一次等价 IPC。
          if (queueRefreshTimer) {
            clearTimeout(queueRefreshTimer);
            queueRefreshTimer = null;
          }
          void queueQuery().catch(queueErrorHandler);
          // 批量生成把记录写进 gallery.json，但画廊只在进工作台时拉过一次：此处补拉，否则新产出的记录
          // 要重进工作台才看得见（与队列快照同批刷新）。
          galleryLoaded = false;
          void ensureGalleryLoaded().catch(queueErrorHandler);
        }),
      );
      // 「全自动」批次的收尾替换：开始事件先到（后端已持有写锁），汇总事件收尾。
      // 逐张触发的旧实现已移除——后端收尾一次性应用（见 queueStart 的注释），前端只收结果。
      // 两个事件都带 batchId：与当前批次不一致的一律丢弃，避免上一批迟到的事件挂到新批界面。
      unlisteners.push(
        await listen<AutoReplaceStart>('gen:queue:autoreplace:start', (e) => {
          if (e.payload.batchId !== imageaiStore.queueBatchId) return;
          imageaiStore.queueAutoReplacing = true;
          // 同步刷新快照：让 appStore.busy（snapshot.replacing）也变为 true，
          // 复用既有「替换中」禁用逻辑（ReplacePanel / PlayerViewer / SetupCard）。
          void refreshSnapshot().catch(queueErrorHandler);
        }),
      );
      unlisteners.push(
        await listen<AutoReplaceEvent>('gen:queue:autoreplace', (e) => {
          if (e.payload.batchId !== imageaiStore.queueBatchId) return;
          imageaiStore.queueAutoReplacing = false;
          // 只存展示字段（batchId 是内部关联标识）；0 条可写不展示汇总行，但仍要退出写入态。
          const { total, applied, missed, failed } = e.payload.summary;
          imageaiStore.queueAutoReplace = total > 0 ? { total, applied, missed, failed } : null;
          // 替换给画廊记录补了保存落点，刷新让画廊即时可见；快照刷新解除 appStore.busy。
          galleryLoaded = false;
          void ensureGalleryLoaded().catch(queueErrorHandler);
          // 与批量/单人替换走同一刷新出口：同时抬 snapshotVersion，快照预览与名单头像才会重取
          void refreshAfterMappingWrite().catch(queueErrorHandler);
        }),
      );
    } catch (e) {
      for (const un of unlisteners) un();
      throw e;
    }
    // 订阅已建立才回填全量快照：窗口内事件不会丢（见函数头注释）。
    void queueQuery().catch(onError);
    queueListenersInited = true;
  })().finally(() => {
    queueInitPromise = null;
  });
  return queueInitPromise;
}

// ===================== 名单表格勾选（key=uid，切组/翻页不清空） ======================================================

/** 勾选/取消单个球员；v 缺省为取反。 */
export function toggleSelect(uid: string, v?: boolean) {
  imageaiStore.selectedInTable[uid] = v ?? !imageaiStore.selectedInTable[uid];
}

/** 批量勾选/取消一组球员（表头全选作用于当前页数据行）。 */
export function toggleSelectPage(uids: string[], v: boolean) {
  for (const uid of uids) imageaiStore.selectedInTable[uid] = v;
}

/** 清空全部勾选。 */
export function clearSelection() {
  imageaiStore.selectedInTable = {};
}
