/** runTask 的单元测试：状态栏「轻量任务」进度（appStore.task / taskRunning）的生命周期。
 *  这些口径决定「点击四个扫描按钮时进度条是否出现、跑完是否停在 100%、多久后自动清空」，
 *  改动 runTask 或 StatusBar 前先看这里。 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// app.svelte.ts 顶层就 import 了 tauri 的 listen / invoke（模块副作用），跑 runTask 用不到它们，mock 掉即可。
const { invoke, listen } = vi.hoisted(() => ({ invoke: vi.fn(), listen: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('@tauri-apps/api/event', () => ({ listen }));

import { appStore, applySnapshot, BAR_LINGER_MS, filterPlayers, markRosterFilled, matchPlayer, personKindGroup, refreshPackProbe, resetRosterView, rowFormatOf, runTask } from './app.svelte';
import { t } from '../text';
import type { AppSnapshot, DetailedInfo, IntegrityResult, PersonKind, PlayerRecord, RtfScanResult } from '../types';

/** 两条进度通道的清空态（store 里这两个字段的形状一致）。 */
const blank = { status: '', value: 0, current: 0, total: 0 };
/** 状态栏「替换中」的判据来自快照的 replacing 字段。 */
const snap = (replacing: boolean) => ({
  profiles: [], currentProfile: 'No Profile', groups: [], currentGroup: null,
  currentRtf: '', currentFm: '', replacing, configXml: null, logPath: '',
  rosterCount: 0, rosterKind: null as AppSnapshot['rosterKind'],
});
/** 构造一个任意快照（applySnapshot 的入参）。 */
const snapOf = (over: Partial<AppSnapshot> = {}): AppSnapshot => ({ ...snap(false), ...over });

describe('runTask', () => {
  beforeEach(() => {
    // 假定时器：收尾会排一个「BAR_LINGER_MS 后清空」，用假定时器才能断言它，也免得真挂 20 秒。
    vi.useFakeTimers();
    appStore.task = { ...blank };
    appStore.progress = { ...blank };
    appStore.taskRunning = false;
    appStore.snapshot = null;
  });
  afterEach(() => vi.useRealTimers());

  it('点击即切到新任务名下 0%：不残留上一个任务的名称与计数', async () => {
    // 模拟「上一次扫描头像已跑完」留下的收尾态
    appStore.task = { status: '扫描头像', value: 100, current: 14, total: 14 };
    let release = () => {};
    const pending = new Promise<void>((r) => (release = r));
    const running = runTask('扫描RTF', () => pending);

    // 命令还没返回（后端此时正在读文件、数分母，第一条 task:progress 尚未发出）
    expect(appStore.taskRunning).toBe(true);
    expect(appStore.task).toEqual({ status: '扫描RTF', value: 0, current: 0, total: 0 });

    release();
    await running;
    expect(appStore.taskRunning).toBe(false);
  });

  it('命令没来得及上报就结束（小包几毫秒）：收尾补 100%，计数留空', async () => {
    await runTask('扫描头像', async () => {});
    expect(appStore.taskRunning).toBe(false);
    expect(appStore.task).toEqual({ status: '扫描头像', value: 100, current: 0, total: 0 });
  });

  it('中途上报过进度：收尾把 current 补齐到 total，与百分比一致', async () => {
    await runTask('读取快照', async () => {
      appStore.task = { status: '读取快照', value: 50, current: 5, total: 10 };
    });
    expect(appStore.task).toEqual({ status: '读取快照', value: 100, current: 10, total: 10 });
  });

  it('命令抛错：只复位 taskRunning，不谎报 100%', async () => {
    await expect(
      runTask('扫描RTF', async () => {
        throw new Error('RTF 格式不合法');
      }),
    ).rejects.toThrow('RTF 格式不合法');
    expect(appStore.taskRunning).toBe(false);
    expect(appStore.task.value).toBe(0);
  });

  it('跑完保留 100%，到达 BAR_LINGER_MS 后自动清空两条通道', async () => {
    appStore.progress = { status: '完成！', value: 100, current: 0, total: 0 }; // 假设之前跑过替换
    await runTask('检查完整性', async () => {});
    expect(appStore.task.value).toBe(100);

    vi.advanceTimersByTime(BAR_LINGER_MS - 1);
    expect(appStore.task.value).toBe(100); // 还没到点：进度条留着让用户看到

    vi.advanceTimersByTime(1);
    expect(appStore.task).toEqual(blank);
    expect(appStore.progress).toEqual(blank);
  });

  it('20 秒内又点了新任务：旧定时器作废，不会把新任务的进度清掉', async () => {
    await runTask('检查完整性', async () => {});
    let release = () => {};
    const pending = new Promise<void>((r) => (release = r));
    const running = runTask('扫描RTF', () => pending);

    vi.advanceTimersByTime(BAR_LINGER_MS); // 走到上一个任务的清空时刻
    expect(appStore.task.status).toBe('扫描RTF'); // 仍是新任务，没被清空
    expect(appStore.taskRunning).toBe(true);

    release();
    await running;
  });

  it('20 秒内开始了替换：定时器到点也不清空（替换正占着状态栏）', async () => {
    await runTask('检查完整性', async () => {});
    appStore.snapshot = snap(true); // 替换开始
    appStore.progress = { status: '映射球员头像…', value: 66, current: 2, total: 3 };

    vi.advanceTimersByTime(BAR_LINGER_MS);

    expect(appStore.progress.value).toBe(66); // 替换进度没被抹掉
  });
});

/** applySnapshot：作用域（当前档 / 当前组 / 名单）变化时复位「名单可读」标记。
 *  后端在切档 / 切组 / 换名单时会清空名单缓存（commands.rs 的 clear_caches_if_scope_changed），
 *  前端只能从快照的这三个量看出缓存已作废——不复位就会继续显示**上一个档 / 组的名单**。
 *  改动这段、或改后端那个函数前先看这里。 */
describe('applySnapshot', () => {
  const roster = (): RtfScanResult => ({
    total: 3, newgen: 0, detailed: false, format: 'rtf', formatCode: 'basic', language: 'en',
  });

  beforeEach(() => {
    appStore.snapshot = null;
    appStore.rosterReady = false;
    appStore.lastRtfScan = null;
    appStore.rosterSource = null;
    appStore.rosterVersion = 0;
  });

  it('切档：标记复位 + rosterVersion 递增（名单预览回到引导空态）', async () => {
    appStore.snapshot = snapOf({ currentProfile: '档A', currentGroup: 'C:/pack', currentRtf: 'C:/a.rtf' });
    appStore.rosterReady = true;
    appStore.lastRtfScan = roster();
    appStore.rosterSource = { kind: 'fm', path: 'X.fm' };

    await applySnapshot(snapOf({ currentProfile: '档B' }));

    expect(appStore.rosterReady).toBe(false);
    expect(appStore.lastRtfScan).toBeNull();
    expect(appStore.rosterSource).toBeNull();
    expect(appStore.rosterVersion).toBe(1);
  });

  it('切组 / 换名单：同样复位（名单是「当前档当前组的这份名单」）', async () => {
    appStore.snapshot = snapOf({ currentProfile: '档A', currentGroup: 'C:/pack', currentRtf: 'C:/a.rtf' });
    appStore.rosterReady = true;
    await applySnapshot(snapOf({ currentProfile: '档A', currentGroup: 'C:/other', currentRtf: '' }));
    expect(appStore.rosterReady).toBe(false);

    appStore.snapshot = snapOf({ currentProfile: '档A', currentGroup: 'C:/pack', currentRtf: 'C:/a.rtf' });
    appStore.rosterReady = true;
    await applySnapshot(snapOf({ currentProfile: '档A', currentGroup: 'C:/pack', currentRtf: 'C:/b.rtf' }));
    expect(appStore.rosterReady).toBe(false);
  });

  it('同档同组同名单（替换结束后的刷新）：不动标记，刚置上的可读态不被冲掉', async () => {
    appStore.snapshot = snapOf({ currentProfile: '档A', currentGroup: 'C:/pack', currentRtf: 'C:/a.rtf' });
    appStore.rosterReady = true;
    appStore.lastRtfScan = roster();

    await applySnapshot(snapOf({ currentProfile: '档A', currentGroup: 'C:/pack', currentRtf: 'C:/a.rtf', replacing: true }));

    expect(appStore.rosterReady).toBe(true);
    expect(appStore.lastRtfScan).not.toBeNull();
    expect(appStore.rosterVersion).toBe(0);
  });

  it('启动首次赋值（此前没有快照）：不比较、不复位', async () => {
    appStore.rosterReady = true;

    await applySnapshot(snapOf({ currentProfile: '档A' }));

    expect(appStore.rosterReady).toBe(true);
    expect(appStore.rosterVersion).toBe(0);
  });
});

/** 名单双路径（RTF / .fm）与视图切换：replaceReady 就绪判据、markRosterFilled 三标记、
 *  rosterView 复位、全局 basedLabel 不随视图漂移、kind 四值的人员分组与判定列映射。 */
describe('名单双路径与视图切换', () => {
  beforeEach(() => {
    appStore.snapshot = null;
    appStore.rosterReady = false;
    appStore.lastRtfScan = null;
    appStore.rosterSource = null;
    appStore.rosterVersion = 0;
    appStore.rosterView = 'all';
  });

  it('markRosterFilled 置位三标记：rosterReady / lastRtfScan / rosterVersion；来源只由扫描写入', () => {
    const scan: RtfScanResult = {
      total: 3, newgen: 0, detailed: true, format: '拓展名单', formatCode: 'extPlayer', language: 'en',
    };
    markRosterFilled(scan, { kind: 'fm', path: 'X.fm' });
    expect(appStore.rosterReady).toBe(true);
    expect(appStore.lastRtfScan).toEqual(scan);
    expect(appStore.rosterVersion).toBe(1);
    expect(appStore.rosterSource).toEqual({ kind: 'fm', path: 'X.fm' });
    // 替换收尾不带来源：沿用扫描时记下的那份，别被冲成 null（否则状态点认不出缓存还是这份 .fm 的）
    markRosterFilled(scan);
    expect(appStore.rosterSource).toEqual({ kind: 'fm', path: 'X.fm' });
  });

  it('resetRosterView 复位为 all', () => {
    appStore.rosterView = 'staff';
    resetRosterView();
    expect(appStore.rosterView).toBe('all');
  });

  it('三种 rosterView 下全局 basedLabel 恒为 colBased（不随视图漂移）', () => {
    appStore.lastRtfScan = {
      total: 1, newgen: 0, detailed: true, format: '拓展名单', formatCode: 'extPlayer', language: 'en',
    };
    for (const v of ['all', 'player', 'staff'] as const) {
      appStore.rosterView = v;
      expect(appStore.basedLabel).toBe(t.table.colBased);
    }
  });

  it('personKindGroup / rowFormatOf：kind 四值映射', () => {
    const rec = (kind: PersonKind): PlayerRecord => ({
      uid: '1', primaryNat: '', secNat: '', name: '',
      hairLength: '', hairColor: '', ethnicityCode: '', kind,
    });
    expect(personKindGroup(rec('playerMale'))).toBe('player');
    expect(personKindGroup(rec('playerFemale'))).toBe('player');
    expect(personKindGroup(rec('staffMale'))).toBe('staff');
    expect(personKindGroup(rec('staffFemale'))).toBe('staff');
    expect(rowFormatOf(rec('playerMale'))).toBe('extPlayer');
    expect(rowFormatOf(rec('playerFemale'))).toBe('extPlayer');
    expect(rowFormatOf(rec('staffMale'))).toBe('extStaff');
    expect(rowFormatOf(rec('staffFemale'))).toBe('extStaff');
  });
});

/** 就绪胶囊（绿/橙两态）与头像包静默探活。
 *  四种判据都收敛到 store getter，顶栏只做展示——改判据先改这里和对应断言。 */
describe('就绪判据与头像包探活', () => {
  const probe = (over: Partial<IntegrityResult> = {}): IntegrityResult => ({
    standard: 2, status: 'complete', missing: [], extra: [], found: 14, expectedTotal: 14, ...over,
  });
  const scan = (total: number): RtfScanResult => ({
    total, newgen: 0, detailed: true, format: '拓展名单', formatCode: 'extPlayer', language: 'en',
  });

  beforeEach(() => {
    invoke.mockReset();
    appStore.snapshot = null;
    appStore.rosterReady = false;
    appStore.lastRtfScan = null;
    appStore.packProbe = null;
    appStore.packProbeGroup = '';
    appStore.packProbing = false;
  });

  it('rosterCacheReady：快照条数或本会话扫描结果任一非空即就绪', () => {
    appStore.snapshot = snapOf({ rosterCount: 5 });
    expect(appStore.rosterCacheReady).toBe(true);

    appStore.snapshot = snapOf({ rosterCount: 0 });
    expect(appStore.rosterCacheReady).toBe(false);
    // 扫描成功立刻置本地标记（不等快照重拉），也必须算就绪。
    markRosterFilled(scan(3), { kind: 'memory', path: '' });
    expect(appStore.rosterCacheReady).toBe(true);
    expect(appStore.rosterSource).toEqual({ kind: 'memory', path: '' });
  });

  it('archiveReady：档 + 组 + 头像包 complete + 名单非空，缺一即橙', () => {
    const ready = { currentProfile: '档A', currentGroup: 'C:/pack', rosterCount: 3 };
    appStore.snapshot = snapOf(ready);
    appStore.packProbe = probe();
    appStore.packProbeGroup = 'C:/pack';
    expect(appStore.archiveReady).toBe(true);

    // 头像包未探活：即便其余条件齐备也不绿。
    appStore.packProbe = null;
    expect(appStore.archiveReady).toBe(false);

    // 探活结论属于别的组：不能把当前组的胶囊染绿。
    appStore.packProbe = probe();
    appStore.packProbeGroup = 'C:/other';
    expect(appStore.archiveReady).toBe(false);

    // 目录不完整（fixable）同样不算合法。
    appStore.packProbeGroup = 'C:/pack';
    appStore.packProbe = probe({ status: 'fixable', missing: ['Asian'] });
    expect(appStore.archiveReady).toBe(false);

    // 包合法但名单缓存为空：未就绪。
    appStore.packProbe = probe();
    appStore.snapshot = snapOf({ ...ready, rosterCount: 0 });
    expect(appStore.archiveReady).toBe(false);

    // 未激活档：未就绪。
    appStore.snapshot = snapOf({ ...ready, currentProfile: 'No Profile' });
    expect(appStore.archiveReady).toBe(false);
  });

  it('refreshPackProbe：只采纳与发起时同组的结论', async () => {
    appStore.snapshot = snapOf({ currentProfile: '档A', currentGroup: 'C:/pack' });
    invoke.mockResolvedValue(probe());
    await refreshPackProbe();
    expect(invoke).toHaveBeenCalledWith('probe_pack', { imgDir: 'C:/pack' });
    expect(appStore.packProbe?.status).toBe('complete');
    expect(appStore.packProbeGroup).toBe('C:/pack');
    expect(appStore.packProbing).toBe(false);

    // 探活途中切组：旧结论必须丢弃，当前组保持未确认。
    let release = (_: IntegrityResult) => {};
    invoke.mockReset();
    invoke.mockImplementation(() => new Promise<IntegrityResult>((r) => (release = r)));
    const pending = refreshPackProbe();
    appStore.snapshot = snapOf({ currentProfile: '档A', currentGroup: 'C:/other' });
    release(probe());
    await pending;
    expect(appStore.packProbeGroup).toBe('C:/pack');
    expect(appStore.archiveReady).toBe(false);
  });
});

describe('名单搜索口径（filterPlayers / matchPlayer）', () => {
  const detailed = (club: string): DetailedInfo => ({
    skinCode: '', avatar: '', isNewgen: '', club,
    age: '', height: '', based: '', preferredJob: '',
    ca: '', pa: '', rca: '', gender: '', extraFields: [],
  });
  const rec = (over: Partial<PlayerRecord> = {}): PlayerRecord => ({
    uid: '1', primaryNat: '', secNat: '', name: '',
    hairLength: '', hairColor: '', ethnicityCode: '', kind: 'playerMale',
    ...over,
  });
  const rows = [
    rec({ uid: 'r-2000472008', name: 'Pepe Sáenz', primaryNat: 'ESP' }),
    rec({ uid: 'r-2000472009', name: 'John Smith', primaryNat: 'USA', detailed: detailed('Arsenal') }),
    rec({ uid: 'r-2000472010', name: '张三', primaryNat: 'CHN' }),
  ];

  it('UID / 姓名 / 国籍 / 俱乐部任一命中，大小写不敏感', () => {
    expect(filterPlayers(rows, '2000472008').map((r) => r.uid)).toEqual(['r-2000472008']);
    expect(filterPlayers(rows, 'pepe').map((r) => r.uid)).toEqual(['r-2000472008']);
    expect(filterPlayers(rows, 'USA').map((r) => r.uid)).toEqual(['r-2000472009']);
    expect(filterPlayers(rows, 'arsenal').map((r) => r.uid)).toEqual(['r-2000472009']);
    expect(filterPlayers(rows, '张').map((r) => r.uid)).toEqual(['r-2000472010']);
    // 基础名单没有俱乐部：空串不参与匹配；空搜索原样返回（且是副本，排序不会改到源数组）。
    expect(filterPlayers([rows[0]], 'arsenal')).toEqual([]);
    const all = filterPlayers(rows, '   ');
    expect(all).toEqual(rows);
    expect(all).not.toBe(rows);
  });

  it('不跨字段拼出假命中（UID 尾 + 姓名头）', () => {
    // 逐字段匹配时不会出现的组合：UID 以 20 结尾、姓名以 04 开头，拼起来才凑出 "2004"。
    const r = rec({ uid: 'r-20', name: '04 号球员' });
    expect(filterPlayers([r], '2004')).toEqual([]);
    expect(matchPlayer(r, '2004')).toBe(false);
    // 单字段内仍照常命中。
    expect(filterPlayers([r], 'r-20')).toEqual([r]);
    expect(matchPlayer(r, '04')).toBe(true);
  });
});
