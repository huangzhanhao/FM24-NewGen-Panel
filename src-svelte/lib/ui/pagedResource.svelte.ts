/**
 * 本地分页骨架（名单预览 / 快照预览共用）：后端给出全量（换代时取一次，全量或流式分批皆可），
 * 分页/筛选/排序全在前端内存完成——翻页/搜索/排序/行数变化都不产生任何后端往返。
 *
 * 【分工】组件持有搜索草稿（paged.searchDraft，输入框直接绑定）与筛选/排序状态；
 * 草稿经 commitSearch 提交为 paged.search（防抖 / 回车 / 清空 / 失焦），opts.select 读的是**已生效**的
 * 这个词——大名单上每次按键都整表过滤会卡，输入与重算必须解耦。本骨架负责：换代取全量、页码、
 * 切片（view）、错误兜底。
 *
 * 【每页行数 = 布局自适应，无行数常量】传入 opts.pane（恒渲染的 .table-pane）即开启：
 * 面板装得下几行，每页就是几行。行数 = floor((.table-scroll.clientHeight − --table-head-h) / --table-row-h)
 * （clientHeight 是浏览器布局后的实测值，工具条一排/两排、常驻横滚条占位都已自动扣好；表头与行高
 * 统一为 38px，常驻横滚条槽位由卡片底部留白抵消，行数不随横向溢出与否变化）。
 * ResizeObserver 只随高度变化重算——本地切片零成本。
 *
 * 【换代】resetKey 变化 → 复位 + 重取全量；令牌防乱序：晚到的旧响应不得覆盖新结果。
 *
 * 【为什么全量不进 $state】名单可达二十万行：放进响应式数组后，push、切片、整表过滤都会
 * 逐个建下标信号并惰性代理化对象，多批叠加足以把主线程按死。
 * 这里用普通数组持有数据本体，另用 version 这个 $state 作为唯一响应式信号：读 result 的 getter
 * 即订阅 version，派生（filtered/view）随批次落地重算，而数据本身零代理开销。
 */
export interface PagedResourceOptions<T> {
  /** 取全量（换代且门控放行时调用一次）。与 fetchStream 至少给一个；快照预览走这条全量通道。 */
  fetch?: () => Promise<T[]>;
  /** 流式取数：提供时优先于 fetch。每批到达即经 onBatch 交付，调用方不必等整份读完；
   *  null = 已交付的批次作废（重新取数前的重置信号）。promise resolve 即流结束。
   *  isStale 在换代后返回 true：数据源据此中断后续分块拉取，不再空跑整条流。 */
  fetchStream?: (onBatch: (batch: T[] | null) => void, isStale: () => boolean) => Promise<void>;
  /** 换代键：变化即换代（复位 + 重新取全量）。 */
  resetKey: () => string | number;
  /** 载入门控：false 时不取数（快照侧 readable=false 的引导空态）。 */
  shouldLoad?: () => boolean;
  /** 换代复位后的组件侧清理（清排序/头像账等）。 */
  onReset?: () => void;
  /** 取数失败：返回空全量并自行提示。 */
  onError?: (e: unknown) => T[];
  /** 组件的筛选/排序（读组件本地状态的纯函数）；分页切片在其后执行。 */
  select?: (items: T[]) => T[];
  /** 表格面板（恒渲染）。提供即开启「每页行数随面板高度自适应」。 */
  pane?: () => HTMLElement | undefined;
  /** 数据落地后的回调（null = 已交付内容作废，累计派生量应清零）。
   *  给「按批累计」类派生量用（如名单里球员/职员是否都在场）：组件不必在每个分块到达时
   *  对十几万行的全量结果反复整表扫描。
   *  两条通道都会调用，回调方不必区分取数方式：
   *  - 流式：每批到达调一次；
   *  - 全量：整份落地时调一次（把整份当一批）；
   *  - 取数失败：先调 null 作废已交付内容，onError 给了兜底数据时再把它当一批调一次。 */
  onBatchData?: (batch: T[] | null) => void;
}

/** 搜索防抖间隔：输入停顿这么久才把草稿提交为生效搜索词。
 *  250ms 是「跟手」与「不白算」的折中：更短在快速输入时几乎等于每键都算，更长会让人觉得没反应；
 *  回车 / 清空 / 失焦另有 immediate 通道，不必等这一档。 */
const SEARCH_DEBOUNCE_MS = 250;

export class PagedResource<T> {
  /** 当前页码（0 起）——模板可 bind:page={paged.page}。 */
  page = $state(0);
  /** **已生效**的搜索词——opts.select 读它；由 commitSearch 从 searchDraft 提交后才会变。 */
  search = $state('');
  /** 搜索框草稿——模板 bind:value 绑这个。输入只改它，不立刻重算：
   *  大名单（十几万行）每按键都整表过滤会明显卡顿，停顿 SEARCH_DEBOUNCE_MS 后才提交。 */
  searchDraft = $state('');
  /**
   * 全量结果；null = 尚无数据或取数失败。
   * 【普通数组，不是 $state】十几万行若放进响应式数组，每次 push 都要建索引信号，读取时还会
   * 逐个惰性代理化对象，整份追加 + 反复整表扫描足以卡死主线程。
   * 这里用私有普通数组承载，靠 version 自增通知派生重算——读取本 getter 即订阅 version。
   */
  get result(): T[] | null {
    void this.version; // 订阅：派生/模板读 result 时会随版本号重算
    return this.#raw;
  }
  /** 数据版本号：每批落地/清空时自增（全量结果的唯一响应式信号）。 */
  version = $state(0);
  /**
   * 每页行数：由面板高度实测写入（#measure），**没有设计常量**。
   * 初值 0 = 未测量；实测发生在挂载 effect（同步），早于异步取数返回，用户看不到中间态。
   */
  pageSize = $state(0);
  /**
   * 取数是否在途（含流式逐批交付期间）。供「流式期间先别做重活」的消费方判断：
   * 排序、跨页统计这类 O(n log n)/O(n) 的工作放到载入完成后再跑一次，比每批都跑划算。
   */
  loading = $state(false);

  readonly #opts: PagedResourceOptions<T>;
  #raw: T[] | null = null; // 全量数据本体（普通数组，不建代理/信号；响应性由 version 表达）
  #version = 0; // 纯数字计数器（非响应式）：避免在 effect 里对 $state 做「先读后写」形成自依赖
  #token = 0; // 令牌：换代后，在途旧响应不得写回
  #searchTimer: ReturnType<typeof setTimeout> | null = null; // 搜索防抖定时器

  constructor(opts: PagedResourceOptions<T>, wiring?: { manual?: boolean }) {
    this.#opts = opts;
    // 数据源二选一：两个都缺时骨架只会永远空态，构造期就报出来（不是运行期静默无数据）
    if (!opts.fetch && !opts.fetchStream) {
      throw new Error('createPagedResource 需要 fetch 或 fetchStream 之一作为数据源');
    }
    if (wiring?.manual) return;
    // 行数自适应：滚动盒 clientHeight 是浏览器布局后的实测值（工具条换行/横滚条占位都已扣除），
    // 同时观测 pane 与实际 .table-scroll 的高度；空态 ↔ 表格是条件渲染，childList 补挂/补测。
    // 只认高度变化：纵滚条进出只改宽度，若也重测会形成「减行→条消失→加行→条又出现」的自激环。
    $effect(() => {
      const pane = opts.pane?.();
      if (!pane) return;
      let lastH = -1;
      const remeasure = () => {
        const scroller = pane.querySelector<HTMLElement>('.table-scroll');
        if (!scroller || scroller.clientHeight === lastH) return; // 空态等挂载；纯宽度变化忽略
        lastH = scroller.clientHeight;
        this.#measure(pane);
      };
      const ro = new ResizeObserver(remeasure);
      ro.observe(pane);
      const observed = new WeakSet<Element>();
      const track = (el: Element | null) => {
        if (el && !observed.has(el)) {
          observed.add(el);
          ro.observe(el);
        }
      };
      track(pane.querySelector('.table-scroll'));
      remeasure();
      const mo = new MutationObserver(() => {
        track(pane.querySelector('.table-scroll'));
        remeasure();
      });
      mo.observe(pane, { childList: true });
      return () => {
        ro.disconnect();
        mo.disconnect();
      };
    });
    // 页码越界回写：筛选/换代/窗口缩放后总页数会变少，view 里夹住的是**显示值**，
    // page 仍是旧值。不回写的话「下一页」会从越界页起步、把用户卡在空页上一格。
    // 写成 last 后条件不再成立，effect 自然收敛（不会自激）。
    // 【载入中不夹】流式交付期间 total 还在涨，此刻的「越界」是暂时的；若夹掉，
    // 组件重挂时恢复的页码（store 里的第 N 页）会在数据到达前被清零，切台回来永远停在第 1 页。
    $effect(() => {
      if (this.loading || this.result === null) return;
      const size = Math.max(1, this.pageSize);
      const last = Math.max(0, Math.ceil(this.filtered.length / size) - 1);
      if (this.page > last) this.page = last;
    });
    // 换代/门控变化：复位并重取全量（门控分支在 #load 里；此处读取 shouldLoad 是为了追踪）
    $effect(() => {
      opts.resetKey();
      opts.shouldLoad?.();
      this.#applyReset();
      void this.#load();
    });
    // 卸载清理：组件销毁时清掉挂起的搜索防抖，避免定时器在实例消失后再写一次状态
    $effect(() => () => this.#clearSearchTimer());
  }

  /**
   * 面板装得下几行，每页就是几行。直接读 .table-scroll 的实测 clientHeight——
   * 工具条一排/两排（窄栏 flex 换行）、常驻横滚条占位，浏览器布局时都已扣除，
   * JS 不再维护固定区减法常数。表头用独立令牌 --table-head-h（现与行高同为 38px）；
   * 常驻横滚条槽位由卡片底部留白抵消，行数不随横向溢出与否变化。
   */
  #measure(pane: HTMLElement): void {
    const scroller = pane.querySelector<HTMLElement>('.table-scroll');
    if (!scroller) return; // 空态：滚动盒条件渲染，挂载后由 childList 通告补测
    const cs = getComputedStyle(pane);
    const n = Number.parseFloat(cs.getPropertyValue('--table-row-h'));
    const row = Number.isFinite(n) && n > 0 ? n : 38; // 表体行高
    const h = Number.parseFloat(cs.getPropertyValue('--table-head-h'));
    const head = Number.isFinite(h) && h > 0 ? h : row; // 表头高（缺省退回行高）
    // 可用高减掉粘顶表头，再按行高切片；夹 1 行下限（极小窗下纵滚条不可避免）
    this.pageSize = Math.max(1, Math.floor((scroller.clientHeight - head) / row));
  }

  /** 筛选/排序后的**全量**结果（未分页）；供「跨页全选」这类需要拿到全部筛选行的操作使用。 */
  filtered = $derived.by(() =>
    this.#opts.select ? this.#opts.select(this.result ?? []) : (this.result ?? []),
  );

  /** 筛选/排序后的当前页视图（模板与派生状态只读这里）。 */
  view = $derived.by(() => {
    const size = Math.max(1, this.pageSize); // 未测量（0）时退化为单行/页，测量后立即正确
    const all = this.filtered;
    const total = all.length;
    const last = Math.max(0, Math.ceil(total / size) - 1);
    const page = Math.min(this.page, last); // 筛选后总页数变少时夹住，避免空页
    const start = page * size;
    return { total, items: all.slice(start, start + size) };
  });

  /** 总页数（按筛选后的 total，至少 1 页）。 */
  totalPages = $derived(Math.max(1, Math.ceil(this.view.total / Math.max(1, this.pageSize))));

  /** 换代复位：回第 1 页、清搜索、作废在途取数并清空全量，然后重取。 */
  reset(): void {
    this.#applyReset();
    void this.#load();
  }

  /**
   * 提交搜索草稿。普通输入按 SEARCH_DEBOUNCE_MS 防抖；清空、回车、失焦传 `immediate=true` 立即生效。
   *  - 词没变（例如只补了个空格）时既不重算、也不把页码拨回第 1 页；
   *  - 每次提交都会清掉挂起的上一档，避免旧词稍后把新词覆盖掉。
   */
  commitSearch(immediate = false): void {
    this.#clearSearchTimer();
    if (immediate || this.searchDraft.trim() === '') {
      this.#applySearch();
      return;
    }
    this.#searchTimer = setTimeout(() => {
      this.#searchTimer = null;
      this.#applySearch();
    }, SEARCH_DEBOUNCE_MS);
  }

  #applySearch(): void {
    const next = this.searchDraft.trim();
    if (next === this.search) return;
    this.search = next;
    this.page = 0; // 换了搜索词：从第 1 页看起
  }

  #clearSearchTimer(): void {
    if (this.#searchTimer === null) return;
    clearTimeout(this.#searchTimer);
    this.#searchTimer = null;
  }

  #applyReset(): void {
    this.#clearSearchTimer(); // 挂起的旧词不得在换代后把草稿写回来
    this.page = 0;
    this.search = '';
    this.searchDraft = '';
    this.#setRaw(null);
    this.#token++;
    this.#opts.onReset?.();
  }

  /** 替换全量数据并推进版本号（唯一写入点，避免漏掉响应性通知）。 */
  #setRaw(next: T[] | null): void {
    this.#raw = next;
    this.#bumpVersion();
  }

  /** 推进版本号：先自增普通计数器，再纯写入 $state。
   *  不能写成 `this.version++`——那会先读后写，在 effect 中调用时 effect 会依赖自己刚写的状态，
   *  触发无限重跑（启动即卡死的根因）。 */
  #bumpVersion(): void {
    this.version = ++this.#version;
  }

  /** 取数有了确定结果（整份落地 / 失败兜底）：写入全量并通知回调。
   *  失败时多调一次 null：此前流式交付过的批次已被整份替换，累计派生量不能继续按它们算。 */
  #settle(next: T[] | null, failed: boolean): void {
    this.#setRaw(next);
    if (failed) this.#opts.onBatchData?.(null);
    if (next !== null) this.#opts.onBatchData?.(next);
  }

  /** 失败收尾：只在本次取数仍有效时落状态（过期的失败不落）。 */
  #fail(e: unknown, mine: number): void {
    if (mine !== this.#token) return;
    this.#settle(this.#opts.onError ? this.#opts.onError(e) : null, true);
  }

  async #load(): Promise<void> {
    if (this.#opts.shouldLoad?.() === false) return; // 门控：未就绪时不取数（快照侧引导空态）
    const mine = ++this.#token;
    // 只由「本次仍有效」的取数落下 loading，过期的旧流不得把新一次的头收掉
    const stop = () => {
      if (mine === this.#token) this.loading = false;
    };
    this.loading = true;
    const stream = this.#opts.fetchStream;
    if (stream) {
      // 流式：先置空全量，此后每批到达即追加——首屏随首批就绪，不必等整份读完
      this.#setRaw([]);
      try {
        await stream(
          (batch) => {
            if (mine !== this.#token) return; // 期间换代：旧流后续批次不得写回
            if (batch === null) {
              this.#setRaw([]);
              this.#opts.onBatchData?.(null); // 已交付批次的累计派生量一并作废
              return;
            }
            // 【整批替换，不原地 push】filtered 的零拷贝快路会把结果数组原样交回；
            // 原地追加会让派生值引用不变，Svelte 判定「没变化」，下游 view 永远不重算。
            // 【首批 slice()】不直接持有数据源交来的数组：那是调用方的对象，若它复用自己的缓冲
            // 继续写下一批，界面里的数据会跟着悄悄变。slice 只是一次指针拷贝。
            // 【concat 的代价】每批 O(n)，累计 O(n²/批大小)：8192 分批、20 万行约百万级指针拷贝，
            // 可接受；若把 PLAYERS_CHUNK_LIMIT 调到很小，这里会明显变慢，届时改分块数组 + 视图层拼接。
            this.#raw = this.#raw === null || this.#raw.length === 0 ? batch.slice() : this.#raw.concat(batch);
            this.#bumpVersion(); // 每批只通知一次（不是每行）
            this.#opts.onBatchData?.(batch);
          },
          () => mine !== this.#token, // 换代即告知数据源停止后续拉取
        );
      } catch (e) {
        this.#fail(e, mine);
      } finally {
        stop();
      }
      return;
    }
    const fetch = this.#opts.fetch;
    if (!fetch) {
      stop();
      return; // 构造期已保证二者其一，这里只为类型收窄
    }
    let got: T[];
    try {
      got = await fetch();
    } catch (e) {
      this.#fail(e, mine);
      stop();
      return;
    }
    if (mine !== this.#token) return; // 期间又换代：整份作废
    this.#settle(got, false);
    stop();
  }
}

/** 工厂：组件用 `const paged = createPagedResource<T>({ ... })` 创建（构造期自动接线 effect）。 */
export function createPagedResource<T>(opts: PagedResourceOptions<T>): PagedResource<T> {
  return new PagedResource<T>(opts);
}
