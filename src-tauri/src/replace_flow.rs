//! Replace Faces 流水线：
//! 「读取名单缓存并过滤 → 布局判定与拦截 → 逐球员抽图 → 写 config.xml」四阶段串行编排。
//!
//! 【约定】名单只来自缓存快照（ReplaceParams.roster），本模块不读名单文件、不区分名单来源。
//! 现有映射的判据取本档本组的存档快照（`ReplaceParams::source_xml`），不读头像包里的共享
//! config.xml——后者切档恢复失败时会残留别档内容。
//! 进度经 progress 回调上报：各阶段区间由下方 STAGE_* 常量定义，阶段内按
//! 「第 n 个 / 共 total 个」折算成百分比在状态栏进度条中显示。
//! 执行中的关键步骤经 LogSink 记录日志。
use crate::face_mapper::{FaceMapper, MapStep, Mode};
use crate::facepack_scanner::{self, PackLayout, PackScan};
use crate::logger::LogSink;
use crate::rtf_scanner::{PlayerRecord, RosterCounts, RosterSummary, NEWGEN_UID_PREFIX};
use crate::templates::{RuleConfig, IMPLEMENTED_STANDARDS};
use crate::xml_parser::{self, MappingEntry};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// 进度回调：status = 阶段文案；value = 总进度百分比；current/total = 阶段内的
/// 「第 n 个 / 共 total 个」（纯阶段锚点传 0/0，状态栏据此不显示计数）。
pub type ProgressFn<'a> = &'a mut dyn FnMut(&str, u8, usize, usize);

/// 各阶段占用的总进度区间（左端即该阶段对外报的锚点）。
/// 区间必须相邻不重叠，否则后一阶段从低位起步会把进度条拉回去。
/// 宽度按实测耗时分配：逐球员抽图是主计数阶段，独占 30→90，其余阶段各 10 个百分点。
const STAGE_RTF: (u8, u8) = (0, 10);        // 读取名单缓存并过滤
const STAGE_INDEX: (u8, u8) = (10, 20);     // 读取头像包索引（扫盘或复用缓存）
const STAGE_XML: (u8, u8) = (20, 30);       // 读取现有 config.xml（Preserve/Overwrite）
const STAGE_PLAYERS: (u8, u8) = (30, 90);   // 逐球员抽图（大名单替换的主计数阶段）

/// 收尾锚点：写 config.xml、保存存档元数据、完成。
/// 锚点设为常量便于与 STAGE_* 统一调整，避免改区间时忘记同步导致进度回退。
const STAGE_WRITE: u8 = 92;
const STAGE_SAVE_META: u8 = 96;
const STAGE_DONE: u8 = 100;

/// 阶段内逐项上报：把 done/total 线性折算进 [from, to] 区间，并附带原始计数。
/// done 超界时夹到右端；total == 0 时取右端兜底。
fn item(progress: ProgressFn, status: &str, (from, to): (u8, u8), done: usize, total: usize) {
    let span = (to - from) as usize;
    let value = if total == 0 {
        to
    } else {
        from + (span * done / total).min(span) as u8
    };
    progress(status, value, done, total);
}

/// 一次替换所需的全部参数（由 commands 层从前端收集后组装）。
/// 名单以缓存快照传入：流水线只读缓存，不读名单文件、不区分名单来源（扫描与来源分派
/// 都收敛在扫描命令与命令层的线程内缓存保障）。
pub struct ReplaceParams {
    pub img_dir: String,        // 头像包目录
    pub mode: Mode,             // 替换模式
    pub filter_newgen: bool,    // 是否只处理随机人
    pub allow_duplicates: bool, // 是否允许图片复用
    pub save_backup: bool,      // 写入前是否备份
    /// 用户已在发起前确认「本次可能清空本档既有映射」（见 commands::preflight_replace）。
    /// 为 true 时写前拦截只记 WARN 并继续写。
    pub allow_blank: bool,
    /// 「扫描头像」缓存的包索引：命中即复用，None 表示现场扫盘。
    pub pre_scan: Option<Arc<crate::facepack_scanner::PackScan>>,
    /// 现有映射的判据来源：当前档当前组的存档快照路径。
    /// 不读 img_dir/config.xml，因为是全档共享的 live 文件，切档恢复失败时会残留别档内容。
    pub source_xml: Option<PathBuf>,
    /// 标准规则配置。
    pub rule_config: RuleConfig,
    /// 最近一次扫描的全量名单快照；「仅随机人」过滤在本流水线完成。
    pub roster: Arc<Vec<PlayerRecord>>,
    /// 名单摘要：格式三件套沿用扫描结论，计数字段由 parse_stage 按全量缓存覆写。
    pub roster_meta: RosterSummary,
}

/// 流水线最终结果：成功 / 被取消 / 失败（带错误信息）。
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Finished,
    Cancelled,
    Failed(String),
}

/// run() 的返回体：结果状态与前端预览所需的数据。
pub struct RunResult {
    pub outcome: Outcome,
    /// 本轮参与替换的名单（未过滤时与缓存共用同一份）。
    pub rtf_data: Arc<Vec<PlayerRecord>>,
    pub mapping: Vec<MappingEntry>,
    /// 名单摘要（格式/语言/条数）：解析成功后带回，随 replace:finished 一并回传前端，
    pub roster: Option<RosterSummary>,
    /// 本轮**现场扫盘**得到的头像包索引（命中「扫描头像」缓存时是 None）。
    /// 带回命令层回填扫描缓存，下次替换同一目录即可复用；失败/取消为 None
    /// （不把半途结果当成现状）。
    pub scan: Option<Arc<PackScan>>,
}

/// 执行整条替换流水线，并统一记录总耗时（成功/取消/失败都记）。
/// 编排主体在 run_body；本函数只负责开始日志与收尾计时。
/// progress 上报进度，cancel 是跨线程取消标志，logger 是日志出口。
/// 阶段内失败/取消统一用 Err(RunResult) 短路返回。
pub fn run(
    params: &ReplaceParams,
    progress: ProgressFn,
    cancel: &AtomicBool,
    logger: &impl LogSink,
) -> RunResult {
    // 开始日志：记录本次参数与输入路径，便于事后复盘。
    logger.info(
        "replace",
        format!(
            "开始替换：模式「{}」｜仅随机人={}｜允许复用={}｜写前备份={}",
            mode_label(&params.mode),
            yes_no(params.filter_newgen),
            yes_no(params.allow_duplicates),
            yes_no(params.save_backup)
        ),
    );
    logger.info("replace", format!("头像包：{}", params.img_dir));
    logger.info("replace", format!("名单缓存 {} 条（最近一次扫描）", params.roster.len()));
    // 记录判据来源：保留/覆写读的是本档本组的存档快照，缺失表示本档还没换过脸。
    // Generate 不读判据，省略此行。
    if params.mode != Mode::Generate {
        match params.source_xml.as_deref() {
            Some(p) if p.is_file() => logger.info(
                "replace",
                format!("现有映射来源（本档快照）：{}", p.display()),
            ),
            Some(p) => logger.info(
                "replace",
                format!(
                    "现有映射来源：本档在此目录尚无快照（{}），按无历史处理",
                    p.display()
                ),
            ),
            None => logger.info("replace", "现有映射来源：无（未取到当前组，按无历史处理）"),
        }
        // 一致性自检：live config.xml 应与本档快照一致。不一致可能是被外部修改，
        // 或切档恢复失败残留了别档内容；两种情况都只记 WARN 不阻断，判据仍以快照为准。
        if let (Some(snap), Ok(live)) = (
            params.source_xml.as_deref().filter(|p| p.is_file()),
            std::fs::read(Path::new(&params.img_dir).join("config.xml")),
        ) {
            if std::fs::read(snap).map(|s| s != live).unwrap_or(false) {
                logger.warn(
                    "replace",
                    "头像包里的 config.xml 与本档存档快照不一致（可能被外部修改，或切档时未恢复成功）：\
                     本次判据以本档快照为准，该文件将被结果覆盖",
                );
            }
        }
    }

    // 计时只覆盖流水线主体（run_body）：开始那三行日志本身的开销不该算进替换耗时。
    let started = Instant::now();
    let result = run_body(params, progress, cancel, logger);
    // 失败的具体原因由命令层记 ERROR，这里只补一条带耗时的 INFO 收尾行。
    let elapsed = started.elapsed();
    match &result.outcome {
        Outcome::Finished => logger.info(
            "replace",
            format!(
                "替换完成：共 {} 条映射，总耗时 {:.1?}",
                result.mapping.len(),
                elapsed
            ),
        ),
        Outcome::Cancelled => logger.info("replace", format!("替换已取消，总耗时 {:.1?}", elapsed)),
        Outcome::Failed(_) => {
            logger.info("replace", format!("替换失败中止，总耗时 {:.1?}", elapsed))
        }
    }
    result
}

/// run 的编排主体：四个阶段串行，任一阶段失败/取消都用 Err(RunResult) 短路返回，
/// 「总耗时」收尾日志由外层 run 统一补（这样取消/失败路径也不会漏掉）。
fn run_body(
    params: &ReplaceParams,
    progress: ProgressFn,
    cancel: &AtomicBool,
    logger: &impl LogSink,
) -> RunResult {
    // 阶段1+2：读取名单缓存并按「仅随机人」过滤（0 → 10%），得到目标名单、全量口径摘要与替换阶段账目。
    let t_read = Instant::now();
    let (rtf_data, roster, counts) = match parse_stage(params, progress, cancel, logger) {
        Ok(d) => d,
        Err(r) => return r,
    };
    logger.info(
        "replace",
        format!(
            "读取名单缓存完成：{} 条{}，读取缓存耗时 {:.1?}",
            counts.rows,
            counts.log_tail(),
            t_read.elapsed()
        ),
    );
    // 阶段3：映射。优先用「扫描头像」的缓存索引建 mapper，否则现场扫描（并把扫出来的索引带回来）。
    let (mapping, fresh_scan) = match map_stage(params, &rtf_data, progress, cancel, logger) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if is_cancelled(cancel) {
        return cancelled();
    }
    // Generate 写前预检：本档快照非空而本次映射为空时中止，config.xml 与快照都不动，
    // 避免把本档整份映射清空。名单只覆盖一部分人（映射变少但不为 0）属正常用法，不中止。
    // allow_blank = 用户已在发起前预检中确认要清空，此时记 WARN 后照写。
    if matches!(params.mode, Mode::Generate) && mapping.is_empty() {
        // 判据为本档快照，三态必须分开：没有快照 / 空表都放行；读不出不能当成 0 条，
        // 否则快照损坏时这条守卫会失效。
        let existing = params
            .source_xml
            .as_deref()
            .filter(|p| p.is_file())
            .map(|p| xml_parser::parse_xml_entries(p).map(|m| m.len()));
        // None 与 Ok(0) 都没有东西可清空，放行；Ok(n>0) 与 Err 都属可疑路径。
        if !matches!(&existing, None | Some(Ok(0))) {
            // 已确认：记 WARN 留痕后照写；未确认：中止。文案区分「能读出条数」与「读不出」。
            if params.allow_blank {
                let what = match &existing {
                    Some(Ok(n)) => format!("本档现有 {n} 条将被覆盖清空"),
                    _ => "本档档景读不出、无法确认会被清空多少条".to_string(),
                };
                logger.warn(
                    "replace",
                    format!(
                    "已按你的确认继续：本次写出 0 条映射，{what}（档景会先轮转备份，可从中找回）"),
                );
            } else {
                return failed(&match &existing {
                    Some(Ok(n)) => format!(
                        "本次会把本档现有 {n} 条映射替换为 0 条（「生成」模式不携带既有条目），已中止：\
                         config.xml 与档景均未改动。多为名单被筛空或头像包内没有图片所致，\
                         请核对名单、UID 与「仅随机人」筛选后重试"),
                    _ => "本次会把本档档景替换为 0 条映射，但档景读不出、无法确认会清空多少条，已中止：\
                          config.xml 与档景均未改动。请先用「读取快照」核对档景是否损坏后重试".to_string(),
                });
            }
        }
    }
    // 阶段4：写 config.xml。把映射结果一次性写入头像包目录。
    if let Err(r) = write_stage(params, &mapping, progress, logger) {
        return r;
    }
    // 阶段5：完成（96 → 100）。上报最后两个进度，返回成功与数据（「总耗时」由外层 run 记）。
    progress("保存存档元数据…", STAGE_SAVE_META, 0, 0);
    progress("完成！", STAGE_DONE, 0, 0);
    RunResult {
        outcome: Outcome::Finished,
        rtf_data,
        mapping,
        roster: Some(roster),
        // 只有「成功且本轮是现场扫盘」时才有值：命令层据此回填缓存（失败/取消不回填）。
        scan: fresh_scan,
    }
}

/// 阶段1+2：读取名单缓存并过滤（0→10%），返回目标名单、摘要与账目。
/// 缓存是唯一数据源：本阶段不读文件；空表直接失败。过滤判据为 uid 带 r- 前缀。
fn parse_stage(
    params: &ReplaceParams,
    progress: ProgressFn,
    cancel: &AtomicBool,
    // 本阶段不发日志（由 run_body 统一记录），故带下划线。
    _logger: &impl LogSink,
) -> Result<(Arc<Vec<PlayerRecord>>, RosterSummary, RosterCounts), RunResult> {
    progress("读取名单缓存…", STAGE_RTF.0, 0, 0);
    let full = params.roster.as_ref();
    if full.is_empty() {
        return Err(failed("名单缓存为空"));
    }
    if is_cancelled(cancel) {
        return Err(cancelled());
    }
    // 不过滤时直接复用缓存句柄：只涨引用计数，避免大名单再深拷贝一次。
    let filtered: Arc<Vec<PlayerRecord>> = if params.filter_newgen {
        Arc::new(full.iter().filter(|p| p.uid.starts_with(NEWGEN_UID_PREFIX)).cloned().collect())
    } else {
        params.roster.clone()
    };
    // 每 4096 条上报一次进度并检查取消（对齐扫描器的批量粒度；大名单在此期间可取消）。
    for (i, _) in full.iter().enumerate() {
        if (i + 1) % 4096 == 0 {
            item(&mut *progress, "筛选名单…", STAGE_RTF, i + 1, full.len());
            if is_cancelled(cancel) {
                return Err(cancelled());
            }
        }
    }
    item(&mut *progress, "筛选名单…", STAGE_RTF, full.len(), full.len());
    if is_cancelled(cancel) {
        return Err(cancelled());
    }
    // 替换阶段账目：rows/kept 以缓存全量与过滤后子集计，dropped 恒 0（校验跳过发生在扫描阶段）。
    let counts = RosterCounts {
        rows: full.len(),
        kept: filtered.len(),
        filtered: full.len() - filtered.len(),
        dropped: 0,
        stray: 0,
    };
    // 摘要按全量缓存口径覆写计数字段（与 query_players 条数一致），格式三件套保留扫描结论。
    let mut summary = params.roster_meta.clone();
    summary.total = full.len();
    summary.newgen = full.iter().filter(|p| p.uid.starts_with(NEWGEN_UID_PREFIX)).count();
    summary.detailed = full.iter().any(|p| p.detailed.is_some());
    Ok((filtered, summary, counts))
}

/// 把 MapStep 折算进对应区间并给出阶段文案。
/// total == 0 表示该步骤刚开始，用区间左端作锚点先亮出阶段名。
fn map_item(progress: ProgressFn, step: MapStep, done: usize, total: usize) {
    let (window, label) = match step {
        MapStep::ReadXml => (STAGE_XML, "读取现有映射…"),
        MapStep::Players => (STAGE_PLAYERS, "映射球员头像…"),
    };
    if total == 0 {
        progress(label, window.0, 0, 0);
    } else {
        item(progress, label, window, done, total);
    }
}

/// 阶段3：识别头像包布局、拦截未实现标准、逐球员抽图（10→90%）。
/// 返回映射与本轮现场扫盘的索引（命中缓存时为 None，不必重写）。
fn map_stage(
    params: &ReplaceParams,
    rtf_data: &[PlayerRecord],
    progress: ProgressFn,
    cancel: &AtomicBool,
    logger: &impl LogSink,
) -> Result<(Vec<MappingEntry>, Option<Arc<PackScan>>), RunResult> {
    progress("读取头像包索引…", STAGE_INDEX.0, 0, 0);
    // 索引耗时 = 扫盘（或复用缓存）+ classify + 规则构造，单独计时便于观察。
    let cached_index = params.pre_scan.is_some();
    let t_index = Instant::now();
    // 借用缓存中的扫描结果零克隆建 mapper；未命中缓存才现场扫盘，并按一级子目录上报进度。
    // 扫出的 PackScan 交回命令层缓存，避免下次重扫。
    let (mut mapper, fresh_scan, index_label) = match &params.pre_scan {
        Some(scan) => {
            let mapper = FaceMapper::from_scan(scan, &params.rule_config, params.source_xml.clone())
                .map_err(|e| failed(&e))?;
            let label = layout_label(&mapper.layout, scan, &params.rule_config);
            (mapper, None, label)
        }
        None => {
            let scan = facepack_scanner::scan_pack_progress(
                &params.img_dir,
                &mut |done, total| {
                    item(&mut *progress, "读取头像包索引…", STAGE_INDEX, done, total)
                },
                cancel,
            )
            // 区分「扫盘中途取消」与「真正的读盘失败」。
            .map_err(|e| {
                if is_cancelled(cancel) {
                    cancelled()
                } else {
                    failed(&e)
                }
            })?;
            let mapper =
                FaceMapper::from_scan(&scan, &params.rule_config, params.source_xml.clone())
                    .map_err(|e| failed(&e))?;
            let label = layout_label(&mapper.layout, &scan, &params.rule_config);
            (mapper, Some(Arc::new(scan)), label)
        }
    };
    logger.info(
        "replace",
        format!(
            "头像包索引完成：{}，耗时 {:.1?}（{}）",
            index_label,
            t_index.elapsed(),
            if cached_index {
                "命中「扫描头像」缓存，未扫盘"
            } else {
                "现场扫盘"
            }
        ),
    );
    // 泛化拦截：标准规则清单外（尚未实现抽图规则）的标准明确报错（如未实现的标准四/五/六等等）。
    if let PackLayout::Standard { standard, .. } = mapper.layout {
        if !IMPLEMENTED_STANDARDS.contains(&standard) {
            return Err(failed(&format!(
                "标准{standard}的抽图规则暂未实现，请检查标准规则配置"
            )));
        }
    }
    // 索引到此为止；下面这段「读现有映射 + 逐球员抽图」另起一个计时器。
    let t_map = Instant::now();
    // Players 步骤的首个锚点表示读映射已结束、开始抽图，据此拆分两段耗时。
    let mut t_players: Option<Instant> = None;
    // 逐球员抽图（内部逐项检查 cancel）；失败与取消按标志区分。
    // 两段进度落在不同区间，避免前一段走满后后一段又从 0% 起算造成回退。
    let mapping = mapper
        .generate_mapping(
            rtf_data,
            params.mode,
            params.allow_duplicates,
            cancel,
            &mut |step, done, total| {
                if step == MapStep::Players && t_players.is_none() {
                    t_players = Some(Instant::now());
                }
                map_item(&mut *progress, step, done, total);
            },
            // 映射内部的处置由 face_mapper 记录；这里只管阶段计时与成败。
            logger,
        )
        .ok_or_else(|| {
            if is_cancelled(cancel) {
                cancelled()
            } else {
                failed("映射失败")
            }
        })?;
    // 抽图耗时从首个 Players 锚点算起，其余为读现有映射耗时。
    let map_elapsed = t_map.elapsed();
    let players_elapsed = t_players.map(|p| p.elapsed()).unwrap_or_default();
    logger.info(
        "replace",
        format!(
            "映射完成：{} 条（模式「{}」），读现有映射 {:.1?}｜逐球员抽图 {:.1?}｜小计 {:.1?}",
            mapping.len(),
            mode_label(&params.mode),
            map_elapsed.saturating_sub(players_elapsed),
            players_elapsed,
            map_elapsed
        ),
    );
    Ok((mapping, fresh_scan))
}

/// 阶段4：把映射结果写入头像包目录的 config.xml。
fn write_stage(
    params: &ReplaceParams,
    mapping: &[MappingEntry],
    progress: ProgressFn,
    logger: &impl LogSink,
) -> Result<(), RunResult> {
    progress("生成 config.xml…", STAGE_WRITE, 0, 0);
    let t = Instant::now();
    xml_parser::write_xml(mapping, Path::new(&params.img_dir), params.save_backup)
        .map_err(|e| failed(&e))?;
    logger.info(
        "replace",
        format!(
            "写入 config.xml：{} 条映射，写前备份={}，耗时 {:.1?}",
            mapping.len(),
            yes_no(params.save_backup),
            t.elapsed()
        ),
    );
    Ok(())
}

// 编排用小工具：取消检查、日志用中文标签，以及 RunResult 构造器。

/// 读取取消标志（只需原子性，用 Relaxed）。
fn is_cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Relaxed)
}

/// 模式的中文名（日志用）。
fn mode_label(mode: &Mode) -> &'static str {
    match mode {
        Mode::Generate => "生成",
        Mode::Preserve => "保留",
        Mode::Overwrite => "覆写",
    }
}

/// 布局判定的中文描述（日志用）。
/// 标准四的 `PackLayout.complete` 是判定层「四层全网格」超集口径，日志里改按完整性反向校验的
/// 一级骨架（`required()`）口径判断齐全/不全，避免与卡片/完整性检查结论不一致。
fn layout_label(layout: &PackLayout, scan: &PackScan, config: &RuleConfig) -> String {
    match layout {
        PackLayout::Flat => "标准一：图片平铺，无种族子目录".into(),
        PackLayout::Empty => "空包（无子目录且无图片）".into(),
        PackLayout::Standard { standard, complete } => {
            let complete = if *standard == 4 {
                match config.dir_specs().into_iter().find(|(t, _)| *t == 4) {
                    Some((_, spec)) => {
                        let required = spec.required();
                        !required.is_empty()
                            && required.iter().all(|d| scan.recursive_pools.contains_key(d))
                    }
                    None => *complete,
                }
            } else {
                *complete
            };
            format!(
                "标准{standard}，{}",
                if complete {
                    "配置目录齐全"
                } else {
                    "配置目录不全"
                }
            )
        }
        PackLayout::Unknown => {
            "无法识别标准：子目录与各标准的目录口径均不匹配，将递归全池随机抽图".into()
        }
    }
}

/// 布尔值的中文（日志用）。
fn yes_no(v: bool) -> &'static str {
    if v {
        "是"
    } else {
        "否"
    }
}

fn failed(msg: &str) -> RunResult {
    RunResult {
        outcome: Outcome::Failed(msg.into()),
        rtf_data: Arc::new(Vec::new()),
        mapping: Vec::new(),
        roster: None,
        scan: None,
    }
}

fn cancelled() -> RunResult {
    RunResult {
        outcome: Outcome::Cancelled,
        rtf_data: Arc::new(Vec::new()),
        mapping: Vec::new(),
        roster: None,
        scan: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logger::{ChannelLogger, LogLine};
    use std::collections::BTreeSet;
    use std::fs;

    fn setup() -> (tempfile::TempDir, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("pack");
        for eth in [
            "SpanMed",
            "Caucasian",
            "Central European",
            "African",
            "MENA",
        ] {
            fs::create_dir_all(img.join(eth)).unwrap();
            for i in 0..2 {
                fs::write(img.join(eth).join(format!("e{i}.png")), b"png").unwrap();
            }
        }
        let rtf = dir.path().join("list.rtf");
        fs::write(
            &rtf,
            "| UID       | Nat  | 2nd Nat | Name   |    |    |   |\n\
             | 2000472008| ESP  |         | Pepe   | 1  | 12 | 1 |\n\
             | 2000472009| USA  |         | John   | 1  | 12 | 0 |\n",
        )
        .unwrap();
        (
            dir,
            rtf.to_string_lossy().to_string(),
            img.to_string_lossy().to_string(),
        )
    }

    /// 预解析夹具名单：生产链路的名单只来自缓存rtf_cache，本模块不读名单文件。
    fn test_roster(path: &Path, nat: Arc<crate::nationality::NationalityTable>) -> Arc<Vec<PlayerRecord>> {
        let logger = ChannelLogger::channel().0;
        let mut scanner = crate::rtf_scanner::RtfScanner::with_nationality(nat);
        scanner.detect_format(path, &logger).unwrap();
        let data = scanner.parse_roster(path, false, &logger).unwrap();
        Arc::new(data)
    }

    /// 夹具名单的摘要（格式沿用扫描结论，计数会被 parse_stage 覆写）。
    fn test_roster_meta(roster: &[PlayerRecord]) -> RosterSummary {
        RosterSummary {
            total: roster.len(),
            newgen: roster.iter().filter(|p| p.uid.starts_with(NEWGEN_UID_PREFIX)).count(),
            detailed: roster.iter().any(|p| p.detailed.is_some()),
            format: "基础名单",
            format_code: crate::rtf_scanner::RtfFormat::Basic,
            language: "English".to_string(),
        }
    }

    #[test]
    fn layout_label_standard4_uses_skeleton_required_semantics() {
        // 主题：L4 —— 标准四日志文案按 required() 一级骨架判齐全/不全，不沿用 PackLayout.complete
        //（后者是四层全网格超集口径，会和卡片/完整性结论打架）。
        let cfg = RuleConfig::builtin();
        let layout = PackLayout::Standard { standard: 4, complete: false };
        let empty_scan = PackScan {
            faces_map: Default::default(),
            root_images: Default::default(),
            recursive_pools: Default::default(),
        };
        assert!(layout_label(&layout, &empty_scan, &cfg).contains("配置目录不全"));
        let skeleton: std::collections::BTreeMap<String, BTreeSet<String>> = cfg
            .standard4
            .grid()
            .first_level()
            .into_iter()
            .map(|d| (d, BTreeSet::new()))
            .collect();
        let scan = PackScan {
            faces_map: Default::default(),
            root_images: Default::default(),
            recursive_pools: skeleton,
        };
        assert!(layout_label(&layout, &scan, &cfg).contains("配置目录齐全"));
    }

    #[test]
    fn happy_path_writes_config_xml() {
        let (_dir, rtf, img) = setup();
        let roster = test_roster(Path::new(&rtf), crate::nationality::NationalityTable::builtin_shared());
        let meta = test_roster_meta(&roster);
        let params = ReplaceParams {
            img_dir: img,
            mode: Mode::Generate,
            filter_newgen: true,
            allow_duplicates: true,
            save_backup: false,
            allow_blank: false,
            pre_scan: None,
            source_xml: None, // 测试都是 Generate 模式（不读判据）；Preserve/Overwrite 的来源另有用例
            rule_config: RuleConfig::builtin(),
            roster,
            roster_meta: meta,
        };
        let cancel = AtomicBool::new(false);
        let mut steps = Vec::new();
        let (logger, log_rx) = ChannelLogger::channel();
        let result = run(
            &params,
            &mut |s, v, _, _| steps.push((s.to_string(), v)),
            &cancel,
            &logger,
        );
        assert_eq!(result.outcome, Outcome::Finished);
        assert_eq!(result.rtf_data.len(), 2);
        assert_eq!(result.mapping.len(), 2);
        // 进度值单调且终值 100
        assert_eq!(steps.last().unwrap().1, 100);
        // 产物可用 xml_parser 解析回来
        let xml =
            xml_parser::parse_xml(Path::new(&params.img_dir).join("config.xml").as_path()).unwrap();
        assert!(xml.contains_key("r-2000472008"));
        // 关键步骤日志按 replace 模块主线校验；跨模块行只要求不出现 ERROR。
        let logs: Vec<LogLine> = log_rx.try_iter().collect();
        let replace_logs: Vec<&LogLine> = logs.iter().filter(|l| l.module == "replace").collect();
        assert!(replace_logs.len() >= 5, "关键步骤日志缺失：{logs:?}");
        assert!(
            replace_logs.last().unwrap().message.contains("替换完成"),
            "replace 主线末条应为完成行：{logs:?}"
        );
        assert!(
            !logs.iter().any(|l| l.level == "ERROR"),
            "happy path 不应有 ERROR 级日志：{logs:?}"
        );
    }

    #[test]
    fn custom_nationality_table_drives_replace() {
        // 自定义对照表把测试数据「火星」解析为 ESP，经标准二 Ethnics 落到 SpanMed 目录；
        // 验证「改表 → 扫描入缓存 → 替换 → 写 config.xml」整条链路。
        let (_dir, rtf, img) = setup();
        fs::write(
            &rtf,
            "| 编号      | 国籍/地区籍 | 第二国籍 | 姓名   |    |    |   |\n\
             | 2000472008| 火星       |          | Pepe   | 1  | 12 | 1 |\n",
        )
        .unwrap();
        let doc = crate::nationality::NationalityDoc {
            languages: vec!["English".into(), "简体中文".into()],
            codes: vec!["ESP".into()],
            mappings: vec![crate::nationality::NationalityMapping {
                code: "ESP".into(),
                language: "简体中文".into(),
                name: "火星".into(),
            }],
        };
        let custom_nat = Arc::new(crate::nationality::NationalityTable::from_doc(doc).unwrap());
        let roster = test_roster(Path::new(&rtf), custom_nat);
        let meta = test_roster_meta(&roster);
        let params = ReplaceParams {
            img_dir: img.clone(),
            mode: Mode::Generate,
            filter_newgen: true,
            allow_duplicates: true,
            save_backup: false,
            allow_blank: false,
            pre_scan: None,
            source_xml: None,
            rule_config: RuleConfig::builtin(),
            roster,
            roster_meta: meta,
        };
        let cancel = AtomicBool::new(false);
        let (logger, _log_rx) = ChannelLogger::channel();
        let result = run(&params, &mut |_, _, _, _| {}, &cancel, &logger);
        assert_eq!(result.outcome, Outcome::Finished);
        assert_eq!(result.rtf_data.len(), 1);
        assert_eq!(result.rtf_data[0].primary_nat, "ESP");
        assert_eq!(result.mapping.len(), 1);
        assert_eq!(result.mapping[0].ethnicity, "SpanMed");
        // 产物 config.xml 同样落在 SpanMed 目录下（写盘用的是同一份映射结果）。
        let xml = xml_parser::parse_xml(Path::new(&img).join("config.xml").as_path()).unwrap();
        assert_eq!(xml["r-2000472008"].ethnicity, "SpanMed");
        assert!(!xml["r-2000472008"].image.is_empty());
    }

    /// 生成模式抽不出映射的现场：包里只有空目录，快照里有 1 条会被清空的映射。
    /// 返回 (临时目录, 头像包目录, 快照路径)。
    fn blanking_setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("pack");
        for eth in ["SpanMed", "Caucasian"] {
            fs::create_dir_all(img.join(eth)).unwrap(); // 目录都在、没有图片 → 映射必为 0 条
        }
        fs::write(
            dir.path().join("list.rtf"),
            "| UID       | Nat  | 2nd Nat | Name   |    |    |   |\n\
             | 2000472008| ESP  |         | Pepe   | 1  | 12 | 1 |\n",
        )
        .unwrap();
        let snap = dir.path().join("snap.xml");
        fs::write(
            &snap,
            "<records>\n<record from=\"SpanMed/e0\" to=\"graphics/pictures/person/2000472008/portrait\"/>\n</records>\n",
        )
        .unwrap();
        (dir, img, snap)
    }

    /// 上述布置的入参；allow_blank 由用例决定。名单为夹具预解析的 1 人快照。
    fn blanking_params(img: &Path, snap: &Path, allow_blank: bool) -> ReplaceParams {
        let dir = img.parent().unwrap();
        let roster = test_roster(&dir.join("list.rtf"), crate::nationality::NationalityTable::builtin_shared());
        let meta = test_roster_meta(&roster);
        ReplaceParams {
            img_dir: img.to_string_lossy().to_string(),
            mode: Mode::Generate,
            filter_newgen: true,
            allow_duplicates: true,
            save_backup: false,
            allow_blank,
            pre_scan: None,
            source_xml: Some(snap.to_path_buf()),
            rule_config: RuleConfig::builtin(),
            roster,
            roster_meta: meta,
        }
    }

    /// 生成模式映射为 0 条时的守卫矩阵：快照（1 条 / 读不出）× allow_blank（未确认 / 已确认）。
    /// 未确认 → 中止，config.xml 与快照都不动；已确认 → 写空表并记 WARN。
    #[test]
    fn generate_blank_mapping_guard_matrix() {
        // (说明, 档景可读, allow_blank)
        let cases: Vec<(&str, bool, bool)> = vec![
            ("未确认：档景 1 条", true, false),
            ("已确认：档景 1 条", true, true),
            ("未确认：档景读不出", false, false),
            ("已确认：档景读不出", false, true),
        ];
        for (name, readable, allow_blank) in cases {
            let (_dir, img, snap) = blanking_setup();
            if !readable {
                fs::write(&snap, [0xff, 0xfe, 0x00, 0xff]).unwrap(); // read_to_string 必失败，但 is_file() 仍为真
            }
            let params = blanking_params(&img, &snap, allow_blank);
            let cancel = AtomicBool::new(false);
            let (logger, log_rx) = ChannelLogger::channel();
            let result = run(&params, &mut |_, _, _, _| {}, &cancel, &logger);
            if allow_blank {
                assert_eq!(result.outcome, Outcome::Finished, "{name}");
                assert_eq!(result.mapping.len(), 0, "{name}");
                // 空表真的落了盘（模板骨架在、0 条映射行）。
                let written = fs::read_to_string(img.join("config.xml")).unwrap();
                assert_eq!(written.matches("<record from=").count(), 0, "{name}: {written}");
                let logs: Vec<LogLine> = log_rx.try_iter().collect();
                assert!(
                    logs.iter().any(|l| l.level == "WARNING" && l.message.contains("已按你的确认继续")),
                    "{name}: 清空这一步要在日志里留痕：{logs:?}"
                );
            } else {
                let Outcome::Failed(msg) = &result.outcome else {
                    panic!("{name}: 应中止而不是照常写完：{:?}", result.outcome);
                };
                let why = if readable { "1 条" } else { "读不出" };
                assert!(
                    msg.contains("已中止") && msg.contains(why),
                    "{name}: 消息要说明拦下了什么：{msg}"
                );
                assert!(!img.join("config.xml").exists(), "{name}: 中止后 config.xml 不该被写出来");
            }
            // 快照在任何分支都不被 run() 改动；读不出时跳过内容比对。
            if readable {
                assert_eq!(
                    fs::read_to_string(&snap).unwrap().matches("<record from=").count(),
                    1,
                    "{name}: 档景不该被动过"
                );
            }
        }
    }

    #[test]
    fn progress_carries_item_counts_and_never_goes_backwards() {
        // 两段窗口（读缓存+过滤 0→10、抽图 30→90）分开，正是为了抽图不会从 0% 起算把进度条拉回去。
        let (_dir, rtf, img) = setup();
        let roster = test_roster(Path::new(&rtf), crate::nationality::NationalityTable::builtin_shared());
        let meta = test_roster_meta(&roster);
        let params = ReplaceParams {
            img_dir: img,
            mode: Mode::Generate,
            filter_newgen: true,
            allow_duplicates: true,
            save_backup: false,
            allow_blank: false,
            pre_scan: None,
            source_xml: None, // 测试都是 Generate 模式（不读判据）；Preserve/Overwrite 的来源另有用例
            rule_config: RuleConfig::builtin(),
            roster,
            roster_meta: meta,
        };
        let cancel = AtomicBool::new(false);
        let (logger, _log_rx) = ChannelLogger::channel();
        let mut steps: Vec<(String, u8, usize, usize)> = Vec::new();
        let result = run(
            &params,
            &mut |s, v, c, t| steps.push((s.to_string(), v, c, t)),
            &cancel,
            &logger,
        );
        assert_eq!(result.outcome, Outcome::Finished);

        // 总百分比单调不减，终值 100
        assert!(
            steps.windows(2).all(|w| w[0].1 <= w[1].1),
            "进度出现回退：{steps:?}"
        );
        assert_eq!(steps.last().unwrap().1, 100);

        // 名单阶段：带条数计数，且最后一条走满（done == total）
        let parse: Vec<_> = steps
            .iter()
            .filter(|s| s.0.starts_with("筛选名单"))
            .collect();
        let last_parse = parse.last().expect("名单阶段应上报逐条进度");
        assert!(last_parse.3 > 0, "名单阶段应带总条数：{steps:?}");
        assert_eq!(last_parse.2, last_parse.3, "名单进度应走满：{steps:?}");

        // 抽图阶段：Generate 模式没有「读现有映射」那一步，计数就是名单人数
        let players: Vec<_> = steps
            .iter()
            .filter(|s| s.0.starts_with("映射球员头像"))
            .collect();
        let last_players = players.last().expect("抽图阶段应上报逐球员进度");
        assert_eq!(last_players.3, 2, "总人数应为名单条数：{steps:?}");
        assert_eq!(last_players.2, 2, "抽图进度应走满：{steps:?}");
        assert!(
            !steps.iter().any(|s| s.0.starts_with("读取现有映射")),
            "Generate 模式不该报读映射阶段：{steps:?}"
        );
    }

    #[test]
    fn cancel_after_parse_skips_pack_scan() {
        // 在名单阶段置位取消：应在过滤完成后立即停止，不进入扫盘。
        // img_dir 指向不存在的目录，若取消失效会以 Failed 收场，便于区分两条路径。
        let (dir, rtf, _img) = setup();
        let roster = test_roster(Path::new(&rtf), crate::nationality::NationalityTable::builtin_shared());
        let meta = test_roster_meta(&roster);
        let params = ReplaceParams {
            img_dir: dir.path().join("nonexistent").to_string_lossy().to_string(),
            mode: Mode::Generate,
            filter_newgen: true,
            allow_duplicates: true,
            save_backup: false,
            allow_blank: false,
            pre_scan: None,
            source_xml: None, // 测试都是 Generate 模式（不读判据）；Preserve/Overwrite 的来源另有用例
            rule_config: RuleConfig::builtin(),
            roster,
            roster_meta: meta,
        };
        let cancel = AtomicBool::new(false);
        let (logger, _log_rx) = ChannelLogger::channel();
        // 用阶段文案而不是固定百分比触发取消，避免进度区间调整后失效。
        // 「筛选名单」是名单阶段的锚点，在此置位等价于「过滤过程中点取消」。
        let result = run(
            &params,
            &mut |s, _, _, _| {
                if s.starts_with("筛选名单") {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            &cancel,
            &logger,
        );
        assert_eq!(result.outcome, Outcome::Cancelled);
    }

    #[test]
    fn empty_roster_cache_fails() {
        // 名单缓存为空是内部守卫。坏名单文件的失败在扫描阶段覆盖，这里只锁「空表必拦」。
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("pack");
        fs::create_dir_all(&img).unwrap();
        let params = ReplaceParams {
            img_dir: img.to_string_lossy().to_string(),
            mode: Mode::Generate,
            filter_newgen: true,
            allow_duplicates: true,
            save_backup: false,
            allow_blank: false,
            pre_scan: None,
            source_xml: None,
            rule_config: RuleConfig::builtin(),
            roster: Arc::new(Vec::new()),
            roster_meta: test_roster_meta(&[]),
        };
        let cancel = AtomicBool::new(false);
        let (logger, _log_rx) = ChannelLogger::channel();
        let result = run(&params, &mut |_, _, _, _| {}, &cancel, &logger);
        assert!(matches!(result.outcome, Outcome::Failed(m) if m.contains("名单缓存为空")));
    }

    #[test]
    fn cancel_before_write_leaves_no_config() {
        let (_dir, rtf, img) = setup();
        let roster = test_roster(Path::new(&rtf), crate::nationality::NationalityTable::builtin_shared());
        let meta = test_roster_meta(&roster);
        let params = ReplaceParams {
            img_dir: img,
            mode: Mode::Generate,
            filter_newgen: true,
            allow_duplicates: true,
            save_backup: false,
            allow_blank: false,
            pre_scan: None,
            source_xml: None, // 测试都是 Generate 模式（不读判据）；Preserve/Overwrite 的来源另有用例
            rule_config: RuleConfig::builtin(),
            roster,
            roster_meta: meta,
        };
        let cancel = AtomicBool::new(false);
        let (logger, _log_rx) = ChannelLogger::channel();
        // 在索引锚点置位取消：扫盘照常完成，随后映射阶段立即退出，不写 config.xml。
        let result = run(
            &params,
            &mut |s, _, _, _| {
                if s.starts_with("读取头像包索引") {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            &cancel,
            &logger,
        );
        assert_eq!(result.outcome, Outcome::Cancelled);
        assert!(!Path::new(&params.img_dir).join("config.xml").exists());
    }

    #[test]
    fn standard3_pack_maps_via_rule_blocks() {
        // 标准三（FolderList 62 目录）+ 规则块检索，三条路径各覆盖一名球员：
        //   ESP 码 1 → 国家块的 "default" → 本国基础池 Spain；
        //   JAM 码 1 → 族群块 Afrocaribbean 的 directly → Mestizo；
        //   USA 码 0 → 族群块 CaucasianNA 的 "default" → CaucasianNA（包内该目录为空）
        //              → 第一级回退仍是它 → 第二级 Fallback=random，从递归全池抽到图。
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("pack");
        let rule_config = RuleConfig::builtin();
        for name in &rule_config.standard3.folder_list {
            fs::create_dir_all(img.join(name)).unwrap();
        }
        fs::write(img.join("Spain").join("sp1.png"), b"png").unwrap();
        fs::write(img.join("Spain").join("sp2.png"), b"png").unwrap();
        fs::write(img.join("Mestizo").join("me1.png"), b"png").unwrap();
        fs::write(img.join("France").join("fr1.png"), b"png").unwrap();
        let rtf = dir.path().join("list.rtf");
        fs::write(
            &rtf,
            "| UID       | Nat  | 2nd Nat | Name   |    |    |   |\n\
             | 2000472008| ESP  |         | Pepe   | 1  | 12 | 1 |\n\
             | 2000472009| JAM  |         | John   | 1  | 12 | 1 |\n\
             | 2000472010| USA  |         | Jack   | 1  | 12 | 0 |\n",
        )
        .unwrap();
        let roster = test_roster(&rtf, crate::nationality::NationalityTable::builtin_shared());
        let meta = test_roster_meta(&roster);
        let params = ReplaceParams {
            img_dir: img.to_string_lossy().to_string(),
            mode: Mode::Generate,
            filter_newgen: true,
            allow_duplicates: true,
            save_backup: false,
            allow_blank: false,
            pre_scan: None,
            source_xml: None, // Generate 模式不读判据
            rule_config,
            roster,
            roster_meta: meta,
        };
        let cancel = AtomicBool::new(false);
        let (logger, _log_rx) = ChannelLogger::channel();
        let result = run(&params, &mut |_, _, _, _| {}, &cancel, &logger);
        assert_eq!(result.outcome, Outcome::Finished);
        assert_eq!(result.mapping.len(), 3);
        let by_uid = |u: &str| result.mapping.iter().find(|m| m.uid == u).unwrap().clone();
        // 国家块 "default" → 本国基础池。
        let esp = by_uid("r-2000472008");
        assert_eq!(esp.ethnicity, "Spain");
        assert!(["sp1", "sp2"].contains(&esp.image.as_str()));
        // 族群块 directly → 指定目录。
        assert_eq!(by_uid("r-2000472009").ethnicity, "Mestizo");
        // 目标目录为空 → 回退链末端 Fallback=random，仍产出可定位的真实文件。
        let usa = by_uid("r-2000472010");
        assert!(
            ["Spain", "Mestizo", "France"].contains(&usa.ethnicity.as_str()),
            "兜底只应在有图的目录里抽，实际：{}",
            usa.ethnicity
        );
        assert!(xml_parser::resolve_image_file(
            Path::new(&params.img_dir),
            &usa.ethnicity,
            &usa.image
        )
        .is_some());
        // config.xml 解析回目录相对路径口径。
        let xml =
            xml_parser::parse_xml(Path::new(&params.img_dir).join("config.xml").as_path()).unwrap();
        assert_eq!(xml["r-2000472008"].ethnicity, "Spain");
        assert_eq!(xml["r-2000472009"].ethnicity, "Mestizo");
    }

    #[test]
    fn flat_pack_end_to_end() {
        // 标准一平铺端到端：无子目录、只有根图（含一张点号文件名）。
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("pack");
        fs::create_dir_all(&img).unwrap();
        for i in 0..4 {
            fs::write(img.join(format!("face{i}.png")), b"png").unwrap();
        }
        fs::write(img.join("x.1.png"), b"png").unwrap();
        let rtf = dir.path().join("list.rtf");
        fs::write(
            &rtf,
            "| UID       | Nat  | 2nd Nat | Name   |    |    |   |\n\
             | 2000472008| ESP  |         | Pepe   | 1  | 12 | 1 |\n\
             | 2000472009| USA  |         | John   | 1  | 12 | 0 |\n\
             | 2000472010| FRA  |         | Pierre | 1  | 12 | 3 |\n",
        )
        .unwrap();
        let roster = test_roster(&rtf, crate::nationality::NationalityTable::builtin_shared());
        let meta = test_roster_meta(&roster);
        let params = ReplaceParams {
            img_dir: img.to_string_lossy().to_string(),
            mode: Mode::Generate,
            filter_newgen: true,
            allow_duplicates: true,
            save_backup: false,
            allow_blank: false,
            pre_scan: None,
            source_xml: None, // 测试都是 Generate 模式（不读判据）；Preserve/Overwrite 的来源另有用例
            rule_config: RuleConfig::builtin(),
            roster,
            roster_meta: meta,
        };
        let cancel = AtomicBool::new(false);
        let (logger, _log_rx) = ChannelLogger::channel();
        let result = run(&params, &mut |_, _, _, _| {}, &cancel, &logger);
        assert_eq!(result.outcome, Outcome::Finished);
        assert_eq!(result.mapping.len(), 3);
        for m in &result.mapping {
            assert!(m.ethnicity.is_empty()); // 平铺种族为空串
                                             // 每条映射的图名都能在包根命中真实文件（file_stem 规则贯通）。
            assert!(
                xml_parser::resolve_image_file(Path::new(&params.img_dir), "", &m.image).is_some()
            );
        }
        // 全程未创建任何子目录。
        let subdirs = fs::read_dir(&params.img_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .count();
        assert_eq!(subdirs, 0);
        // 写出的 config.xml 每行 from="图名"，解析回 ethnicity==""。
        let xml =
            xml_parser::parse_xml(Path::new(&params.img_dir).join("config.xml").as_path()).unwrap();
        assert_eq!(xml.len(), 3);
        assert!(xml.values().all(|e| e.ethnicity.is_empty()));
    }

    #[test]
    fn unknown_nested_pack_end_to_end() {
        // 无法识别布局（含孙目录）→ 递归全池随机，from 统一写相对路径。
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("pack");
        fs::create_dir_all(img.join("weirdA/sub")).unwrap();
        fs::write(img.join("weirdA/i.png"), b"png").unwrap();
        fs::write(img.join("weirdA/sub/j.png"), b"png").unwrap();
        fs::write(img.join("r.png"), b"png").unwrap();
        let rtf = dir.path().join("list.rtf");
        fs::write(
            &rtf,
            "| UID       | Nat  | 2nd Nat | Name   |    |    |   |\n\
             | 2000472008| ESP  |         | Pepe   | 1  | 12 | 1 |\n\
             | 2000472009| USA  |         | John   | 1  | 12 | 0 |\n\
             | 2000472010| FRA  |         | Pierre | 1  | 12 | 3 |\n",
        )
        .unwrap();
        let roster = test_roster(&rtf, crate::nationality::NationalityTable::builtin_shared());
        let meta = test_roster_meta(&roster);
        let params = ReplaceParams {
            img_dir: img.to_string_lossy().to_string(),
            // 禁重复：池恰好 3 张、名单 3 人 → from 全集必等于递归池全集（确定性断言）。
            mode: Mode::Generate,
            filter_newgen: true,
            allow_duplicates: false,
            save_backup: false,
            allow_blank: false,
            pre_scan: None,
            source_xml: None, // 测试都是 Generate 模式（不读判据）；Preserve/Overwrite 的来源另有用例
            rule_config: RuleConfig::builtin(),
            roster,
            roster_meta: meta,
        };
        let cancel = AtomicBool::new(false);
        let (logger, _log_rx) = ChannelLogger::channel();
        let result = run(&params, &mut |_, _, _, _| {}, &cancel, &logger);
        assert_eq!(result.outcome, Outcome::Finished);
        assert_eq!(result.mapping.len(), 3);
        // 禁重复 + 池恰好 3 张 → from 全集 = 递归池全集（根/子/孙全部进入结果）。
        let froms: BTreeSet<String> = result
            .mapping
            .iter()
            .map(|m| xml_parser::record_from(&m.ethnicity, &m.image))
            .collect();
        assert_eq!(
            froms,
            BTreeSet::from([
                "r".to_string(),
                "weirdA/i".to_string(),
                "weirdA/sub/j".to_string()
            ])
        );
        // config.xml 解析回 (相对目录, 词干)，且 resolve 能按同口径命中真实文件。
        let xml =
            xml_parser::parse_xml(Path::new(&params.img_dir).join("config.xml").as_path()).unwrap();
        assert_eq!(xml.len(), 3);
        for e in xml.values() {
            assert!(xml_parser::resolve_image_file(
                Path::new(&params.img_dir),
                &e.ethnicity,
                &e.image
            )
            .is_some());
        }
    }

    // ---- 静态判据：生产代码不得读取名单文件或分派来源 -----------------------------------------------

    #[test]
    fn production_code_never_reads_roster_files() {
        // 判据只约束生产代码（#[cfg(test)] 之前）；测试模块用扫描器预解析夹具不受影响。
        let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/replace_flow.rs")).unwrap();
        let prod = src.split_once("#[cfg(test)]").map(|(p, _)| p).unwrap_or(&src);
        for banned in ["RtfScanner", "detect_format", "parse_roster_progress", "rtf_path", ".fm"] {
            assert!(!prod.contains(banned), "生产代码不得出现 {banned}（名单只读缓存，不读文件不按来源分派）");
        }
    }

    // ---- 两份 RosterCounts 互不套用 ---------------------------------------------------------------------------

    #[test]
    fn two_rostercounts_are_independent() {
        // 扫描阶段账目：国籍非法的行计入 dropped，filtered 恒 0。
        let dir = tempfile::tempdir().unwrap();
        let rtf = dir.path().join("list.rtf");
        fs::write(
            &rtf,
            "| UID       | Nat  | 2nd Nat | Name   |    |    |   |\n\
             | 2000472008| ESP  |         | Pepe   | 1  | 12 | 1 |\n\
             | 2000472009| XXX  |         | John   | 1  | 12 | 0 |\n",
        )
        .unwrap();
        let (logger, _log_rx) = ChannelLogger::channel();
        let mut scanner = crate::rtf_scanner::RtfScanner::with_nationality(
            crate::nationality::NationalityTable::builtin_shared(),
        );
        scanner.detect_format(&rtf, &logger).unwrap();
        let (scan_data, scan_counts) = scanner
            .parse_roster_progress(&rtf, false, &logger, &AtomicBool::new(false), &mut |_, _| {})
            .unwrap();
        assert!(scan_counts.dropped > 0 && scan_counts.filtered == 0, "扫描阶段账目：{scan_counts:?}");
        assert_eq!(scan_data.len(), scan_counts.kept);

        // 替换阶段账目：dropped 恒 0，过滤差量进 filtered。
        // 名单放一条非随机人（uid 无 r- 前缀）与一条随机人，filter_newgen=true 时过滤 1 条。
        let mut mixed = scan_data.clone();
        mixed.push(PlayerRecord {
            uid: "2000472099".to_string(), // 无 r- 前缀：非随机人
            primary_nat: "ESP".to_string(),
            ..PlayerRecord::default()
        });
        let roster = Arc::new(mixed);
        let params = ReplaceParams {
            img_dir: dir.path().join("pack").to_string_lossy().to_string(),
            mode: Mode::Generate,
            filter_newgen: true,
            allow_duplicates: true,
            save_backup: false,
            allow_blank: false,
            pre_scan: None,
            source_xml: None,
            rule_config: RuleConfig::builtin(),
            roster: Arc::clone(&roster),
            roster_meta: test_roster_meta(&roster),
        };
        let (filtered, _summary, replace_counts) = match parse_stage(
            &params,
            &mut |_, _, _, _| {},
            &AtomicBool::new(false),
            &logger,
        ) {
            Ok(v) => v,
            Err(r) => panic!("parse_stage 不应失败：{:?}", r.outcome),
        };
        // RosterCounts 逐字段断言：rows=缓存全量、kept=过滤后子集、filtered=差量、dropped/stray 恒 0。
        assert_eq!((replace_counts.rows, replace_counts.kept, replace_counts.filtered, replace_counts.dropped, replace_counts.stray), (2, 1, 1, 0, 0), "替换阶段账目");
        assert_eq!(filtered.len(), 1);
        assert!(
            replace_counts.dropped == 0 && scan_counts.dropped > 0 && replace_counts.filtered > 0 && scan_counts.filtered == 0,
            "两份账目字段同名但语义不同，禁止互相套用：scan={scan_counts:?} replace={replace_counts:?}"
        );
        // log_tail 文案：扫描侧报「跳过不合法」，替换侧报「按仅随机人过滤」。
        assert!(scan_counts.log_tail().contains("跳过不合法"));
        assert!(replace_counts.log_tail().contains("按仅随机人过滤"));
    }
}
