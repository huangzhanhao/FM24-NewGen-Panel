/**
 * 名单全量共享源 —— 名单预览表（PlayersTable）与单人替换卡（PlayerViewer）读同一份名单。
 *
 * 【为什么要共享】两处此前各自调 queryPlayersStream 拉全量：同一份名单读了两遍、
 * 反序列化了两遍，前端同时持有两套十几万行 PlayerRecord（内存直接翻倍），
 * 且两处内容可能不同步（一边已换代、一边还是旧名单）。共享之后：一条流、一个数组、
 * 一次反序列化，两个界面同源。
 *
 * 【为什么是模块级】名单预览表是条件渲染的（名单/快照 Tab 切换即卸载，见
 * RosterSnapshotTabs.svelte），单人替换卡只在替换台挂着——两者挂载期并不重合，
 * 「复用某个组件实例里的数据」在切 Tab 时会断档重来。共享源的生命周期必须独立于组件。
 *
 * 【换代键】appStore.rosterVersion：扫描成功、替换收尾、切档切组都会 +1。
 * 代次一变即重取，旧流按令牌作废（迟到的旧批次不得写回）。
 *
 * 【两份数组的分工】#rows 是当前代次的渐进名单（逐批换新引用，表格随到随显）；
 * #settled 是最近一次完整落地的名单（换代重取期间单人卡搜索用它：拿半份名单搜会漏命中）。
 * 落地之后两者是同一个引用，不额外占内存。
 *
 * 【内存纪律】全量名单是普通数组（不进 $state）：十几万条逐个代理化会卡死主线程
 * （见 pagedResource 的同款说明）。只把 revision/loading 等标量放进 $state 作响应式信号。
 */
import { api } from '../services/api';
import { appStore, personKindGroup } from './app.svelte';
import type { PagedSource } from '../ui/pagedResource.svelte'; // 类型导入：不产生运行时依赖
import type { PlayerRecord } from '../types';

/** 全应用唯一的名单共享源（模块级：生命周期独立于任何组件的挂载）。 */
export class RosterStore {
  // —— 数据本体（普通数组，不进 $state：十几万条逐个代理化会卡死主线程）——
  /** 当前代次的渐进名单：逐批换新引用（引用变化即下游重算的信号）。 */
  #rows: PlayerRecord[] | null = null;
  /** 最近一次完整落地的名单：换代重取期间单人卡搜索用它（半份名单搜会漏命中）。 */
  #settled: PlayerRecord[] | null = null;
  /** 已取过的代次（= appStore.rosterVersion）；-1 = 当前无数据。 */
  #generation = -1;
  /** 换代令牌：在途旧流不得写回。 */
  #token = 0;
  /** 持有者计数：无人使用时回收全量（不留十几万行在后台占着）。 */
  #holders = 0;
  /** 最近一次失败（普通字段：takeError 取走后清空，避免两处各弹一次窗）。 */
  #error: unknown | undefined = undefined;
  /** 回收定时器：延迟一拍再清空，避免「旧组件卸载、新组件紧接着挂载」时白清一次。 */
  #releaseTimer: ReturnType<typeof setTimeout> | null = null;

  // —— 响应式输出（只放标量）——
  /** 数据版本号：每次内容变更 +1（派生的唯一通知信号）。 */
  revision = $state(0);
  /** 取数在途（含逐批交付期间）。 */
  loading = $state(false);
  /** 完整落地代数：每次「整份名单落地或作废」+1（消费方据此收尾，如裁剪命中 UID）。 */
  settledCount = $state(0);
  /** 失败代数：每次取数失败 +1（消费方据此弹窗；错误体只给第一个取走者）。 */
  errorVersion = $state(0);
  /** 名单内容特征（按批累计）：球员/职员是否都在场、有无拓展字段与性别。 */
  hasPlayer = $state(false);
  hasStaff = $state(false);
  hasDetailed = $state(false);
  hasGender = $state(false);

  /** 分页骨架用的数据源视图：只读不复制全量。 */
  readonly source: PagedSource<PlayerRecord> = {
    rows: () => this.rows,
    revision: () => this.revision,
    loading: () => this.loading,
  };

  /**
   * 当前代次的渐进名单（普通数组；批次到达即换新引用）。读它即订阅 revision：
   * 数据一变，依赖它的派生自动重算。null = 尚无数据。
   */
  get rows(): PlayerRecord[] | null {
    void this.revision; // 订阅：批次落地即失效重算
    return this.#rows;
  }

  /**
   * 最近一次完整落地的名单：换代重取期间单人卡搜索用它——用半份名单搜会漏命中。
   * （新名单落地后两者同引用，不额外占内存。）
   */
  get settledRows(): PlayerRecord[] | null {
    void this.settledCount; // 订阅：新名单落地即失效重算
    return this.#settled;
  }

  /**
   * 确保某代次的名单已取（幂等）：同一代次并发调用合并成一条流，换代才重取。
   */
  ensure(generation: number): void {
    if (generation === this.#generation) return; // 同代已在途或已取完
    this.#generation = generation;
    void this.#load(generation);
  }

  /**
   * 取得一份引用（消费方挂载期间持有）：返回释放函数。
   * 最后一个使用者释放时回收全量——切去 AI 台等无人使用的时机，不留十几万行在后台。
   */
  retain(): () => void {
    this.#holders++;
    this.#cancelRelease();
    let released = false;
    return () => {
      if (released) return;
      released = true;
      this.#holders--;
      if (this.#holders > 0) return;
      // 延迟一拍再清：同一次切换里新组件可能紧接着挂载（换 Tab/换工作台），先清会白清一次又重取。
      this.#releaseTimer = setTimeout(() => {
        this.#releaseTimer = null;
        if (this.#holders > 0) return;
        this.#drop();
      }, 0);
    };
  }

  /** 取走最近一次失败（只给第一个调用方）：两个消费方不会各弹一次窗。 */
  takeError(): unknown | undefined {
    const e = this.#error;
    this.#error = undefined;
    return e;
  }

  /** 取消待执行的回收（有人又用上了）。 */
  #cancelRelease(): void {
    if (this.#releaseTimer === null) return;
    clearTimeout(this.#releaseTimer);
    this.#releaseTimer = null;
  }

  /** 没人用了：作废在途流、清空全量（下次取用按当前代次重取）。 */
  #drop(): void {
    this.#token++;
    this.loading = false;
    this.#setRows(null);
    this.#setSettled(null);
    this.#generation = -1;
    this.#resetFlags();
  }

  async #load(generation: number): Promise<void> {
    const mine = ++this.#token;
    this.loading = true;
    this.#setRows(null); // 换代即清空渐进名单：旧代不许与新代混读
    this.#resetFlags();
    let acc: PlayerRecord[] = [];
    try {
      await api.queryPlayersStream(
        (batch) => {
          if (mine !== this.#token) return; // 换代：旧流批次丢弃
          if (batch === null) {
            // 后端缓存换代：已交付批次作废，从头重取（见 api.queryPlayersStream 协议）
            acc = [];
            this.#resetFlags();
            this.#setRows(null);
            return;
          }
          this.#accumulate(batch);
          // 整份换新数组：引用变化是下游派生重算的信号（原地 push 会让视图不再刷新）
          acc = acc.length === 0 ? batch.slice() : acc.concat(batch);
          this.#setRows(acc);
        },
        () => mine !== this.#token, // 换代即中断后续分块
      );
      if (mine !== this.#token) return;
      this.#setSettled(this.#rows ?? []); // 完整落地：与渐进名单同引用；真空名单给 []（null 只表示「尚无数据」）
    } catch (e) {
      if (mine !== this.#token) return;
      this.#error = e;
      this.errorVersion = ++this.#errorCounter;
      this.#setRows(null);
      this.#setSettled(null);
      this.#generation = -1; // 本代取数失败：允许下次重取
    } finally {
      if (mine === this.#token) this.loading = false;
    }
  }

  /** 内容特征复位：新名单的特征重新累计（旧代特征不能套到新代头上）。 */
  #resetFlags(): void {
    this.hasPlayer = false;
    this.hasStaff = false;
    this.hasDetailed = false;
    this.hasGender = false;
  }

  /**
   * 按批累计名单内容特征：球员/职员是否都在场、有无拓展字段与性别。
   * 只扫新到的这一批，四类都命中后提前退出——不在整表上反复扫。
   */
  #accumulate(batch: PlayerRecord[]): void {
    for (const r of batch) {
      if (personKindGroup(r) === 'player') this.hasPlayer = true;
      else this.hasStaff = true;
      if (r.detailed) this.hasDetailed = true;
      if (r.detailed?.gender) this.hasGender = true;
      if (this.hasPlayer && this.hasStaff && this.hasDetailed && this.hasGender) break;
    }
  }

  /** 换掉渐进名单并通知下游（引用变化即重算信号）。 */
  #setRows(next: PlayerRecord[] | null): void {
    this.#rows = next;
    this.revision = ++this.#revisionCounter;
  }

  /** 换掉完整名单并通知下游（落地/作废各通知一次）。 */
  #setSettled(next: PlayerRecord[] | null): void {
    this.#settled = next;
    this.settledCount = ++this.#settledCounter;
  }

  // 纯数字计数器（非响应式）：避免在 effect 里对 $state 做「先读后写」形成自依赖
  #revisionCounter = 0;
  #settledCounter = 0;
  #errorCounter = 0;
}

/** 全应用唯一的名单共享源（模块级：生命周期独立于任何组件的挂载）。 */
export const rosterStore = new RosterStore();

/**
 * 在组件里订阅名单共享源：换代（appStore.rosterVersion 变化）自动重取，
 * 组件卸载时释放引用（最后一个使用者离开即回收全量）。
 * 必须在组件初始化期调用；两处都订阅也只发一条流（ensure 按代次去重）。
 */
export function useRoster(): void {
  // 读 appStore.rosterVersion 建立依赖：换代即重取
  $effect(() => {
    rosterStore.ensure(appStore.rosterVersion);
  });
  // 引用计数：卸载即释放（effect 的返回值即清理函数）
  $effect(() => rosterStore.retain());
}

/**
 * 在组件里订阅名单取数失败：错误体只给第一个取走者（两处消费方不会各弹一次窗）。
 * 必须在组件初始化期调用。
 */
export function useRosterError(onError: (e: unknown) => void): void {
  $effect(() => {
    void rosterStore.errorVersion; // 订阅：失败代数变化才取错误
    const e = rosterStore.takeError();
    if (e !== undefined) onError(e);
  });
}
