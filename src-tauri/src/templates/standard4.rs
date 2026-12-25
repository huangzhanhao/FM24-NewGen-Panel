//! 标准四：头像包按「种族码 / 肤色码 / 发长码 / 发色码」四码逐级分层组织（如 `3/12/2/7`）。
//! 抽图逻辑 = 已知码对应的固定维精确匹配 → 缺码/未知的维天然自由 → 目录仍不可用时按
//! `RelaxOrder` 逐级放宽（通配发色 → 通配发长 → 通配肤色 → 全池）→ 仍无图才跳过。
//! 【发色码 1 是「未知」哨兵】取码时把 `hair_color=1` 视为该维缺失（自由维），不会去精确命中
//! `*/1`；发长码 0（光头）照常保留发色维，不做任何「跳过发色维」的特殊分支。
//! 规则全部来自 `assets/standard4.json`（内置默认）与 `data/rules/standard4.json`（用户可编辑），
//! 本模块不硬编码任何目录名或码表。
//!
//! 【目录结构为什么是逐码分层，而不是单层拼接】
//!   ① 一级目录只有 `CodeDomains.Ethnicity` 个（默认 11 个种族码），往下依次是肤色码、发长码、发色码：
//!      用户能在资源管理器里按码逐层定位，AI 批量出图也只需沿四段 `mkdir -p`；
//!   ② 单层拼接（`3-12-2-7`、`3122`）把四段码压成一个不可再分的名字：既不能按种族/肤色批量浏览，
//!      批量生成时也表达不出「这一肤色下的全部发型」这类区块，扩充码域时还得整体重命名；
//!   ③ 层序与挑选头像的决策方向一致（从粗到细），放宽规则正好从最右段开始通配 ——
//!      看路径就知道放宽会落到哪一级，路径语义与裁决顺序同构。
//!
//! 【为什么没有 FolderList（目录清单）】四码全组合 = 11×20×6×19 = 25080 个叶子目录：
//!   ① 判定与完整性核算只需要回答「这个包内实际出现的名字合不合法」，那是 O(段数) 的形状判断
//!      （见 `facepack_scanner::CodeGrid`），不需要枚举叶子；
//!   ② 把两万多个字符串写进 json、常驻内存、逐条比对，等于把一个 O(1) 判断摊成 O(25080)，
//!      还会让「检查完整性」报出两万多个缺失目录、让「一键创建」去建几万个空目录；
//!   ③ 码域是唯一真源：改一档码域就只需改 `CodeDomains`，而硬清单漏一条就是
//!      「结构完全正确的包被判成无法识别」这种静默故障。
use super::{pick_from_all_dirs, pick_from_dirs, sorted_unique, PickRule, PickedImage, Pools, RuleFile, SkipReason};
pub use crate::facepack_scanner::CodeAxis;
use crate::facepack_scanner::CodeGrid;
use crate::json_store;
use crate::rtf_scanner::PlayerRecord;
use crate::xml_parser::record_from;
use rand::RngExt;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// 四个维度：与 FM 名单字段一一对应（种族码 / 肤色码 / 发长码 / 发色码）。
/// 【Serde 名即 RelaxOrder 里的书写形式】`"Ethnicity"` / `"Skin"` / `"HairLength"` / `"HairColor"`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CodeDim {
    Ethnicity,
    Skin,
    HairLength,
    HairColor,
}

impl CodeDim {
    /// 该维在目录路径里的段位（0 起）。
    fn slot(self) -> usize {
        match self {
            CodeDim::Ethnicity => 0,
            CodeDim::Skin => 1,
            CodeDim::HairLength => 2,
            CodeDim::HairColor => 3,
        }
    }
}

/// 码域：每一维的 `(首码, 码数)`。与目录结构一一对应，改这里就改了整棵树的形状。
/// `CodeAxis` 定义在 `facepack_scanner`（与 `CodeGrid` 网格轴共用同一份 `end`/`holds` 实现），此处重导出。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CodeDomains {
    pub ethnicity: CodeAxis,   // (0, 11)：FM 种族码 0–10
    pub skin: CodeAxis,        // (0, 20)：FM 肤色码 0–19（仅拓展名单有这一列）
    pub hair_length: CodeAxis, // (0, 6)：FM 发长码 0–5（0 = 光头）
    pub hair_color: CodeAxis,  // (1, 19)：FM 发色码 1–19（1 = 未知）
}

impl CodeDomains {
    /// 第 `slot` 段（0 种族 / 1 肤色 / 2 发长 / 3 发色）的码域。
    fn at(&self, slot: usize) -> CodeAxis {
        match slot {
            0 => self.ethnicity,
            1 => self.skin,
            2 => self.hair_length,
            _ => self.hair_color,
        }
    }
}

/// 标准四规则配置（四码分层目录）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Standard4Config {
    #[serde(default)]
    pub version: u8, // "Version"：配置格式版本，必须为 1
    #[serde(default)]
    pub code_domains: CodeDomains, // "CodeDomains"：四维码域
    #[serde(default)]
    pub relax_order: Vec<CodeDim>, // "RelaxOrder"：码不全时逐级放宽的顺序（先放宽的排前面）
    /// 目录形状（由 `CodeDomains` 现算，不落盘、不进 json）：判定与抽图共用这一份。
    #[serde(skip)]
    grid: CodeGrid,
}

impl Standard4Config {
    /// 由码域刷出目录形状。**每次**从 json 读入后都要调一次（`#[serde(skip)]` 字段不会自动填）。
    pub fn normalize(&mut self) {
        let d = &self.code_domains;
        self.grid = CodeGrid::new(vec![
            (d.ethnicity.first, d.ethnicity.count),
            (d.skin.first, d.skin.count),
            (d.hair_length.first, d.hair_length.count),
            (d.hair_color.first, d.hair_color.count),
        ]);
    }

    /// 判定与完整性核算用的目录形状（`facepack_scanner::DirSpec::Grid` 借它）。
    pub fn grid(&self) -> &CodeGrid {
        &self.grid
    }

    /// 结构校验（配置不变量的守卫）：`RuleConfig::load` 与保存规则文件共用这一个入口。
    /// 【为什么必须拦】码域写 0、放宽顺序缺一维，都不会报错，只会让球员被静默判成
    /// 「目录不可用」而走全池回落 —— 日志里只剩下一句汇总计数，定位成本极高。
    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err(format!(
                "Version 必须为 1（当前 {}）：标准四规则格式已变更，请重新导出规则文件",
                self.version
            ));
        }
        let d = &self.code_domains;
        for (name, axis) in [
            ("Ethnicity", d.ethnicity),
            ("Skin", d.skin),
            ("HairLength", d.hair_length),
            ("HairColor", d.hair_color),
        ] {
            if axis.count == 0 {
                return Err(format!("CodeDomains.{name}.Count 必须大于 0"));
            }
            if axis.end() > 256 {
                // 码值上限是 u8：段名是十进制字符串，但码值表本身容不下超过 256 档。
                return Err(format!("CodeDomains.{name} 的 First + Count 不得超过 256"));
            }
        }
        // RelaxOrder 必须恰好是四个维度各一次：缺一维则放宽链无法穷尽（有些球员永远取不到图），
        // 重复一维则同一级会被放宽两次（层级语义与实际控制流不符）。
        let mut slots: BTreeSet<usize> = BTreeSet::new();
        for dim in &self.relax_order {
            if !slots.insert(dim.slot()) {
                return Err(format!("RelaxOrder 存在重复维度：{dim:?}"));
            }
        }
        if slots.len() != 4 {
            return Err(format!(
                "RelaxOrder 必须恰好包含 Ethnicity / Skin / HairLength / HairColor 各一次（当前 {} 项）",
                self.relax_order.len()
            ));
        }
        Ok(())
    }

    /// 该配置下的目录总规模（一级 + 二级 + 三级 + 四级叶子），只用于说明与自检，
    /// 不参与任何运行时判定 —— 运行时一律按形状算，不展开。
    /// 【白名单】只被单测引用；不要为了「有个调用点」把它塞进日志（每次抽图都算一遍纯属浪费）。
    #[allow(dead_code)]
    pub fn dir_scale(&self) -> (usize, usize) {
        let d = &self.code_domains;
        let (e, s, h, c) = (
            d.ethnicity.count as usize,
            d.skin.count as usize,
            d.hair_length.count as usize,
            d.hair_color.count as usize,
        );
        (e + e * s + e * s * h + e * s * h * c, e * s * h * c)
    }
}

/// FM 发色码的「未知」哨兵：名单里写 1 表示发色未知，不是某个具体发色。
/// - 抽图侧：`codes_of` 把记录里的 1 当作该维缺失（自由维），不会拼出/命中 `*/1` 作为精确目标；
/// - AI 生图侧：1 同样不作为可生成的颜色（也不会成为落盘目录），改从合法发色码域里随机挑一个
///   可生成颜色（见 [`code_dir_with_hair_color`] / `random_hair_color_code`），一次生成只挑一次；
/// - 目录网格保留 1 槽位只是为了兼容历史 `*/1` 目录（见 `CodeAxis`）。
const HAIR_COLOR_UNKNOWN: u8 = 1;

/// 从名单记录取四码（缺失、非数字、超出码域的一律记 None）。
/// 【发色码 1 = 未知】显式归到 None，交给 `matching` 把发色维当自由维（任意发色目录都可命中）。
/// 【发长码 0 = 光头】照常作为第 3 段具体码参与匹配，发色维不因光头而跳过或放宽。
fn codes_of(rec: &PlayerRecord, domains: &CodeDomains) -> [Option<u8>; 4] {
    let skin = rec.detailed.as_ref().map(|d| d.skin_code.as_str()).unwrap_or("");
    let hair_color = parse_code(&rec.hair_color, domains.hair_color)
        .filter(|&code| code != HAIR_COLOR_UNKNOWN);
    [
        parse_code(&rec.ethnicity_code, domains.ethnicity),
        parse_code(skin, domains.skin),
        parse_code(&rec.hair_length, domains.hair_length),
        hair_color,
    ]
}

/// 名单文本按「纯数字」口径解析为 u8：先 trim，必须全为 ASCII 数字且能放进 u8（不做码域判断）。
/// `parse_code`、发色未知哨兵判定与 `image_ai::prompt` 的光头/发色码判定共用这一个口径：
/// `"+1"`、`"1.0"` 不算数字码（按未知/缺失处理），`"00"`、`"07"` 这类前导零写法按数值 0 / 7 处理。
pub(crate) fn parse_digits(raw: &str) -> Option<u8> {
    let s = raw.trim();
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// 解析一维码：空串 / 非纯数字 / 不在该轴码域内 → None。
/// 【为什么不直接 parse】这几列在名单里是文本（随导出语言变化，旧版名单可能整列缺失），
/// 码值一旦越域就必须当作「这一维未知」去放宽，而不是当作首码去命中一个错的目录。
fn parse_code(raw: &str, axis: CodeAxis) -> Option<u8> {
    let v = parse_digits(raw)?;
    axis.holds(v).then_some(v)
}

/// 从发色码域里随机挑一个「可生成」的发色码：未知哨兵 1 只表示未知、不作为可生成的颜色，
/// 其余码域内的码都是合法颜色。码域里除 1 外没有别的码时返回 None（调用方落 `_generated` 根）。
pub fn random_hair_color_code(domains: &CodeDomains) -> Option<u8> {
    let axis = domains.hair_color;
    let codes: Vec<u8> = (axis.first as u16..axis.end())
        .map(|v| v as u8)
        .filter(|&code| code != HAIR_COLOR_UNKNOWN)
        .collect();
    if codes.is_empty() {
        return None;
    }
    Some(codes[rand::rng().random_range(0..codes.len())])
}

/// 四个具体码齐全时返回精确目录 `种族码/肤色码/发长码/发色码`。
/// 发色码 `1`（未知）不落 `*/1`、也不落 `_generated` 根：改随机挑一个合法发色码；
/// 也用 `code_dir_with_hair_color` 传入「本次生成已选定的码」把随机值消掉，避免各挑各的。
/// 其余任一码缺失、越域（如发色 0/20、缺肤色码）仍返回 None（落 `_generated` 根）。
/// 【为什么单独暴露】AI 存图的默认落点（`commands::derive_pool`）要用**同一口径**拼目录，
/// 否则「抽图从哪个目录取」与「生成图落到哪个目录」各算一套，AI 出的图永远补不进抽图池。
#[allow(dead_code)] // 兼容入口：生产带已选发色码走 code_dir_with_hair_color，单测/契约仍用此名
pub fn code_dir(rec: &PlayerRecord, domains: &CodeDomains) -> Option<String> {
    code_dir_with_hair_color(rec, domains, None)
}

/// 同 [`code_dir`]，但允许传入**本次生成已选定**的发色码（提示词渲染时挑出的同一个值）。
/// 语义：
/// - `hair_color` 是合法且非 1 的码 → 用它（即使名单发色是 1 或映射被改成「未知」随机）；
/// - 否则名单里的具体发色码（非 1）→ 用名单码；
/// - 名单发色是未知哨兵 1 → 在码域内随机挑一个可生成颜色（排除 1）；
/// - 其余情况（缺肤色码、发色为空/越域等）→ None。
pub fn code_dir_with_hair_color(
    rec: &PlayerRecord,
    domains: &CodeDomains,
    hair_color: Option<u8>,
) -> Option<String> {
    let [e, s, h, c] = codes_of(rec, domains);
    // 哨兵判定与 `parse_code` 同一口径（纯数字）：`"+1"` 不是数字码，不得当成未知哨兵去随机挑色码，
    // 否则提示词/目录会与「非数字 → 该维 None → 落 `_generated` 根」的约定分叉。
    let is_unknown_sentinel = parse_digits(&rec.hair_color) == Some(HAIR_COLOR_UNKNOWN);
    let color = hair_color
        .filter(|&code| code != HAIR_COLOR_UNKNOWN && domains.hair_color.holds(code))
        .or(c)
        .or_else(|| is_unknown_sentinel.then(|| random_hair_color_code(domains)).flatten());
    Some(format!("{}/{}/{}/{}", e?, s?, h?, color?))
}

/// 本标准的可编辑规则文件登记（命令层查表用）。
pub fn rule_file() -> RuleFile {
    RuleFile {
        name: "standard4",
        path: |data_dir: &Path| rule_path(data_dir),
        save: save_file,
    }
}

/// 用户可编辑规则文件路径：<data_dir>/rules/standard4.json。
fn rule_path(data_dir: &Path) -> PathBuf {
    data_dir.join("rules").join("standard4.json")
}

/// 解析 + 结构校验 + 原子写回：非法内容不写盘，错误信息直接回显给规则编辑对话框。
fn save_file(path: &Path, content: &str) -> Result<(), String> {
    let mut cfg: Standard4Config =
        serde_json::from_str(content).map_err(|e| format!("JSON 格式错误（标准四）：{e}"))?;
    cfg.normalize();
    cfg.validate()?;
    json_store::save(path, &cfg).map_err(|e| format!("写入 {} 失败：{e}", path.display()))
}

/// 只保留「叶子码目录」（四段全在码域内）且非空的池。
/// 一级/二级/三级容器目录、空叶子目录与更深的自建子目录都不是可用码位，不进抽图池。
fn leaf_pools(recursive_pools: &BTreeMap<String, BTreeSet<String>>, grid: &CodeGrid) -> Pools {
    recursive_pools
        .iter()
        .filter(|(dir, stems)| grid.codes(dir).is_some() && !stems.is_empty())
        .map(|(dir, stems)| (dir.clone(), sorted_unique(stems.iter().cloned())))
        .collect()
}

/// 标准四抽图规则：四码目录 + 逐级放宽。
///
/// 【只有一份全池】精确命中、放宽与全池兜底都从同一份池取图：禁重复摘一次即在三处同时生效，
/// 不存在「主池/兜底池同步」问题（口径同标准三）。
pub struct Standard4Rule {
    /// 抽图池：码域内、构造时非空的叶子目录 → 该目录的图片词干（有序，见 `templates::Pools`）。
    pools: Pools,
    /// 与 `pools` 互补：本轮**已发出**的牌。放宽/兜底可能跨目录取图，留一份才能原地重洗
    /// （不变量：`pools[d]` ∪ `dealt[d]` 恒等于建池时 `d` 的全集）。
    dealt: BTreeMap<String, Vec<String>>,
    /// 四码 → 目录名：放宽时按码组合直接命中目录，不必把两万多个码位逐个比对。
    index: BTreeMap<[u8; 4], String>,
    cfg: Standard4Config, // 构造时只拿自己这份配置
    /// 最近一次 None 的成因（只在 pick 返回 None 后被读，初始值无意义）。
    last_skip: SkipReason,
    /// 第 0 级（精确层）命中次数：已知码匹配、缺失/未知维自由（stats 键 "exact_hit"）。
    exact_hits: usize,
    /// 缺码或目标目录不可用、按 RelaxOrder 放宽后取图的次数（stats 键 "relaxed_hit"）。
    relaxed_hits: usize,
    /// 全池层取图的次数（四维全自由 / 放宽链走完兜底；stats 键 "pack_fallback"）。
    pack_fallbacks: usize,
}

/// 自由维集合的位掩码（bit i = 第 i 维自由）：码缺失/未知（含发色码 1）或已放宽。
fn free_mask(codes: &[Option<u8>; 4], relaxed: &[CodeDim]) -> u8 {
    (0..4).fold(0u8, |mask, i| {
        if codes[i].is_none() || relaxed.iter().any(|d| d.slot() == i) {
            mask | (1 << i)
        } else {
            mask
        }
    })
}

/// 按「固定维必须相等、自由维任取」枚举命中的目录（借用 `index` 的目录名，不克隆整份池）。
/// 自由维 = 已放宽的维 ∪ 码本身就缺失/未知的维（含发色码 1）；四维全自由由调用方直接走全池层，
/// 这里返回空集（不再克隆全池目录集合）。
fn matching_dirs<'a>(
    index: &'a BTreeMap<[u8; 4], String>,
    domains: &CodeDomains,
    codes: &[Option<u8>; 4],
    relaxed: &[CodeDim],
) -> BTreeSet<&'a str> {
    let mut allowed = BTreeSet::new();
    let free: Vec<usize> = (0..4)
        .filter(|&i| codes[i].is_none() || relaxed.iter().any(|d| d.slot() == i))
        .collect();
    if free.len() == 4 {
        return allowed;
    }
    let mut key = [0u8; 4];
    for i in 0..4 {
        if free.contains(&i) {
            continue;
        }
        match codes[i] {
            Some(v) => key[i] = v,
            None => return allowed, // 不可达：码缺失的维必定已在 free 里
        }
    }
    // 自由维做笛卡尔积：四维全自由由调用方直接走全池层（这里 free.len() ≤ 3），
    // 默认码域下最多 11×20×19 = 4180 次索引直取（缺种族+缺肤色、放宽发色那一级）；
    // `validate` 允许把码域放大到 First+Count ≤ 256，放大码域会同步放大这里的枚举量。
    let axes: Vec<CodeAxis> = free.iter().map(|&i| domains.at(i)).collect();
    let mut counter: Vec<u16> = axes.iter().map(|a| a.first as u16).collect();
    loop {
        for (k, &i) in free.iter().enumerate() {
            key[i] = counter[k] as u8;
        }
        if let Some(dir) = index.get(&key) {
            allowed.insert(dir.as_str());
        }
        let mut carried = true;
        for k in (0..free.len()).rev() {
            counter[k] += 1;
            if counter[k] < axes[k].end() {
                carried = false;
                break;
            }
            counter[k] = axes[k].first as u16;
        }
        if carried {
            return allowed;
        }
    }
}

impl Standard4Rule {
    /// 按码域过滤出抽图池，并为「按码直取」建一份 四码→目录 的索引。
    /// 键用**递归池**（与一级目录名同口径）：四码目录是 `3/12/2/7` 这样的四级路径，
    /// 一级目录 map（`faces_map`）里根本没有它。
    pub fn new(recursive_pools: &BTreeMap<String, BTreeSet<String>>, cfg: &Standard4Config) -> Self {
        let pools = leaf_pools(recursive_pools, cfg.grid());
        let index: BTreeMap<[u8; 4], String> = pools
            .keys()
            .filter_map(|dir| {
                let codes = cfg.grid().codes(dir)?;
                let key: [u8; 4] = codes.as_slice().try_into().ok()?;
                Some((key, dir.clone()))
            })
            .collect();
        Self {
            pools,
            dealt: BTreeMap::new(),
            index,
            cfg: cfg.clone(),
            last_skip: SkipReason::EmptyPack,
            exact_hits: 0,
            relaxed_hits: 0,
            pack_fallbacks: 0,
        }
    }

    /// 测试用适配：把借用的命中目录收集成 owned 集合便于与 `sset` 比对。
    #[cfg(test)]
    fn matching(&self, codes: &[Option<u8>; 4], relaxed: &[CodeDim]) -> BTreeSet<String> {
        matching_dirs(&self.index, &self.cfg.code_domains, codes, relaxed)
            .into_iter()
            .map(str::to_string)
            .collect()
    }
}

/// Preserve 剔除：按 from 全路径精确匹配清掉已占用项（不跨目录误伤同名图）。
/// 剩牌与已发牌两份都走这里 —— 重洗会把已发牌洗回来，漏一份就是重复发图。
fn retain_unused(pools: &mut Pools, used: &BTreeSet<String>) {
    for (dir, pool) in pools.iter_mut() {
        pool.retain(|s| !used.contains(&record_from(dir, s)));
    }
}

impl PickRule for Standard4Rule {
    fn exclude_used(&mut self, used: &BTreeSet<String>) {
        retain_unused(&mut self.pools, used);
        retain_unused(&mut self.dealt, used);
    }

    fn pick(&mut self, player: &PlayerRecord, duplicates: bool) -> Option<PickedImage> {
        // 四码描述的是球员外貌池；职员没有这层语义，与标准二同口径显式跳过
        // （拿职员的码去套球员目录，会让职员被错误地分配球员外貌，且白耗池内图片）。
        if player.kind.is_staff() {
            self.last_skip = SkipReason::StaffNotApplicable;
            return None;
        }
        let codes = codes_of(player, &self.cfg.code_domains);
        let order = &self.cfg.relax_order;
        // 第 0 级 = 精确层（已知码相等，缺失/未知维自由）；第 1..3 级按 RelaxOrder 依次放宽；
        // 全池层 = 四维全自由（不必再枚举网格，直接按全池计数并结束）。
        // 缺维度会让后续某一级放宽「空转」（自由维集合不变）——这类级直接跳过。
        let mut prev_mask: Option<u8> = None;
        for level in 0..=4 {
            let relaxed: &[CodeDim] = &order[..level.min(order.len())];
            let mask = free_mask(&codes, relaxed);
            if level < 4 && prev_mask == Some(mask) {
                continue;
            }
            prev_mask = Some(mask);
            let full_pool = level == 4 || mask == 0b1111;
            let picked = if full_pool {
                pick_from_all_dirs(&mut self.pools, &mut self.dealt, duplicates)
            } else {
                let allowed = matching_dirs(&self.index, &self.cfg.code_domains, &codes, relaxed);
                pick_from_dirs(&mut self.pools, &mut self.dealt, &allowed, duplicates)
            };
            let Some(img) = picked else {
                if full_pool {
                    break; // 全池都无图可发，再往下也是同一份全池
                }
                continue;
            };
            if full_pool {
                self.pack_fallbacks += 1;
            } else if level == 0 {
                self.exact_hits += 1;
            } else {
                self.relaxed_hits += 1;
            }
            return Some(img);
        }
        // 到这里说明每一级都没图可发。禁重复下 `pick_from_dirs` 会把已发牌洗回，
        // 池不会真的抽干，所以成因只剩「本来就没图 / 全被 Preserve 剔除」。
        self.last_skip = SkipReason::EmptyPack;
        None
    }

    fn last_skip_reason(&self) -> SkipReason {
        self.last_skip
    }

    fn stats(&self) -> Vec<(&'static str, usize)> {
        vec![
            ("exact_hit", self.exact_hits),
            ("relaxed_hit", self.relaxed_hits),
            ("pack_fallback", self.pack_fallbacks),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtf_scanner::{DetailedInfo, PersonKind};
    use crate::templates::RuleConfig;

    fn cfg() -> Standard4Config {
        RuleConfig::builtin().standard4
    }

    /// 四码齐全的球员（按需替换某一码）。
    fn player(uid: &str, eth: &str, skin: &str, hair: &str, color: &str) -> PlayerRecord {
        PlayerRecord {
            uid: uid.into(),
            primary_nat: "ESP".into(),
            sec_nat: String::new(),
            name: "T".into(),
            hair_length: hair.into(),
            hair_color: color.into(),
            ethnicity_code: eth.into(),
            kind: PersonKind::PlayerMale,
            detailed: Some(DetailedInfo { skin_code: skin.into(), ..Default::default() }),
        }
    }

    fn sset(v: &[&str]) -> BTreeSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn builtin_covers_the_whole_code_grid() {
        // 主题：出厂配置的形状 —— 码域、规模、放宽顺序、校验自洽。
        let c = cfg();
        assert_eq!(c.code_domains.ethnicity, CodeAxis { first: 0, count: 11 });
        assert_eq!(c.code_domains.skin, CodeAxis { first: 0, count: 20 });
        assert_eq!(c.code_domains.hair_length, CodeAxis { first: 0, count: 6 });
        // 发色码是 1–19（1 = 未知），不是 0 起：首码必须是 1。
        // 1 槽位保留在网格里（accept 历史 `*/1` 目录、骨架总数 26631），记录里的 1 按未知处理。
        assert_eq!(c.code_domains.hair_color, CodeAxis { first: 1, count: 19 });
        assert_eq!(
            c.relax_order,
            vec![
                CodeDim::HairColor,
                CodeDim::HairLength,
                CodeDim::Skin,
                CodeDim::Ethnicity
            ]
        );
        // 规模：一级 11 + 二级 220 + 三级 1320 + 四级 25080 = 26631 个目录，叶子 25080。
        assert_eq!(c.dir_scale(), (26631, 25080));
        // 形状判定：合法路径收、越域/段数不符/非数字拒（这正是取代 1551 条硬清单的那套判断）。
        let g = c.grid();
        assert!(g.accepts("10/19/5/19"));
        assert!(g.accepts("3"));
        assert!(g.accepts("3/12"));
        assert!(g.accepts("3/12/2/1"), "发色 1 槽位保留在网格里，兼容历史目录");
        assert!(!g.accepts("10/19/5/20"), "发色码 20 越域");
        assert!(!g.accepts("10/19/5/0"), "发色码 0 越域（FM 从 1 起）");
        assert!(!g.accepts("11/0/0/1"), "种族码 11 越域");
        assert!(!g.accepts("3/12/2/7/1"), "五段不是标准四目录");
        assert!(!g.accepts("3/12/2/sub"));
        assert_eq!(g.codes("3/12/2/7"), Some(vec![3, 12, 2, 7]));
        assert_eq!(g.codes("3/12/2"), None, "非叶子目录不进抽图池");
        assert_eq!(g.first_level().len(), 11, "一级目录名只用于登记交集与容器判定");
        // 目录网格的全量展开仍是四层 26631 条且与 dir_scale 一致（按 DFS 父先于子）；
        // 完整性基准另按反向校验只取一级骨架（见 facepack_scanner::DirSpec::required）。
        let all = g.all_dirs();
        assert_eq!(all.len(), 26631);
        assert_eq!(all.len(), c.dir_scale().0);
        assert_eq!(&all[..4], ["0", "0/0", "0/0/0", "0/0/0/1"]);
        assert_eq!(all.last().unwrap(), "10/19/5/19");
        c.validate().unwrap();
    }

    #[test]
    fn validate_rejects_broken_configs() {
        // 主题：结构校验 —— 每种改坏方式都必须被拦下（否则球员被静默判成目录不可用）。
        let mut c = cfg();
        c.version = 2;
        assert!(c.validate().unwrap_err().contains("Version"));
        let mut c = cfg();
        c.code_domains.skin = CodeAxis { first: 0, count: 0 };
        assert!(c.validate().unwrap_err().contains("CodeDomains.Skin"));
        // 越界码域（首码 + 码数超出 u8 表达）必须被拦，防止放宽计数溢出。
        let mut c = cfg();
        c.code_domains.hair_color = CodeAxis { first: 200, count: 100 };
        assert!(c.validate().unwrap_err().contains("First + Count"));
        let mut c = cfg();
        c.relax_order = vec![CodeDim::HairColor, CodeDim::HairColor, CodeDim::Skin, CodeDim::Ethnicity];
        assert!(c.validate().unwrap_err().contains("重复维度"));
        let mut c = cfg();
        c.relax_order = vec![CodeDim::HairColor];
        assert!(c.validate().unwrap_err().contains("RelaxOrder"));
        // 保存链路同一口径：校验失败不写盘。
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("rules/standard4.json");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        assert!(save_file(&p, "{\"CodeDomains\":{\"Ethnicity\":{\"First\":0,\"Count\":0}}}").is_err());
        assert!(!p.exists(), "校验失败不得写盘");
        // 合法内容写盘后可再读回，且形状字段不落盘（由码域现算）。
        save_file(&p, &serde_json::to_string(&cfg()).unwrap()).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains("Grid"), "目录形状是现算的，不该写进 json：{text}");
    }

    #[test]
    fn pick_exact_then_relaxes_then_falls_back_to_whole_pool() {
        // 主题：四码裁决链 —— 精确命中 → 放宽发色 → 放宽发长 → 放宽肤色 → 全池。
        let pools: BTreeMap<String, BTreeSet<String>> = BTreeMap::from([
            ("3/12/2/7".into(), sset(&["a1", "a2"])),
            ("3/12/2/9".into(), sset(&["b1"])),
            ("3/12/3/7".into(), sset(&["c1"])),
            ("3/13/0/1".into(), sset(&["d1"])),
            ("4/0/0/5".into(), sset(&["e1"])),
            ("3/12/2/7/sub".into(), sset(&["ignored"])), // 更深一层不是码位 → 不进池
            ("3/12/2".into(), sset(&["ignored2"])),      // 三级容器目录也不是码位
        ]);
        let mut rule = Standard4Rule::new(&pools, &cfg());
        // ① 四码齐全 → 只可能在 3/12/2/7。
        let img = rule.pick(&player("r-1", "3", "12", "2", "7"), true).unwrap();
        assert_eq!(img.dir, "3/12/2/7");
        // ② 发色码在包里没建（11）→ 放宽发色，命中同种族同肤色同发长的任一发型。
        let img = rule.pick(&player("r-2", "3", "12", "2", "11"), true).unwrap();
        assert!(img.dir.starts_with("3/12/2/"), "应放宽到同发长目录：{img:?}");
        // ③ 发长码也没建（5）→ 再放宽发长，命中同种族同肤色的任一目录。
        let img = rule.pick(&player("r-3", "3", "12", "5", "11"), true).unwrap();
        assert!(img.dir.starts_with("3/12/"), "应放宽到同肤色目录：{img:?}");
        // ④ 肤色码也没建（17）→ 再放宽肤色，命中同种族的任一目录。
        let img = rule.pick(&player("r-4", "3", "17", "5", "11"), true).unwrap();
        assert!(img.dir.starts_with("3/"), "应放宽到同种族目录：{img:?}");
        // ⑤ 连种族码都没建（9）→ 全池兜底。
        let img = rule.pick(&player("r-5", "9", "17", "5", "11"), true).unwrap();
        assert!(
            ["3/12/2/7", "3/12/2/9", "3/12/3/7", "3/13/0/1", "4/0/0/5"].contains(&img.dir.as_str()),
            "{img:?}"
        );
        assert_eq!(
            rule.stats(),
            vec![("exact_hit", 1), ("relaxed_hit", 3), ("pack_fallback", 1)]
        );
        // ⑥ 无拓展名单（没有肤色码）→ 该维从一开始就是自由维，直接落到同种族一级。
        let mut basic = player("r-6", "3", "12", "2", "7");
        basic.detailed = None;
        let img = rule.pick(&basic, true).unwrap();
        assert!(img.dir.starts_with("3/"), "缺肤色码应放宽到同种族：{img:?}");
        // ⑦ 越域码（种族 99 / 发色 0 与 20）与空串都当作「该维未知」，不许解析成首码去命中错目录。
        let mut dirty = player("r-7", "99", "12", "9", "0");
        dirty.detailed = None;
        let img = rule.pick(&dirty, true).unwrap();
        assert!(img.dir.starts_with("3/") || img.dir.starts_with("4/"), "{img:?}");
    }

    #[test]
    fn pick_skips_staff_and_empty_packs() {
        // 主题：跳过成因 —— 职员不参与、空包（含 Preserve 剔除干净）。
        let pools: BTreeMap<String, BTreeSet<String>> =
            BTreeMap::from([("3/12/2/7".into(), sset(&["a1"]))]);
        let mut staff = player("s-1", "3", "12", "2", "7");
        staff.kind = PersonKind::StaffMale;
        let mut rule = Standard4Rule::new(&pools, &cfg());
        assert!(rule.pick(&staff, false).is_none());
        assert_eq!(rule.last_skip_reason(), SkipReason::StaffNotApplicable);
        // 职员不消耗图片池：同一张图仍可发给球员。
        assert!(rule.pick(&player("r-1", "3", "12", "2", "7"), false).is_some());
        // 空包（码域内无任何叶子目录）。
        let mut rule = Standard4Rule::new(&BTreeMap::new(), &cfg());
        assert!(rule.pick(&player("r-1", "3", "12", "2", "7"), true).is_none());
        assert_eq!(rule.last_skip_reason(), SkipReason::EmptyPack);
        // Preserve 剔除：唯一一张被占用后没有可发的图。
        let mut rule = Standard4Rule::new(&pools, &cfg());
        rule.exclude_used(&BTreeSet::from([record_from("3/12/2/7", "a1")]));
        assert!(rule.pick(&player("r-1", "3", "12", "2", "7"), false).is_none());
        assert_eq!(rule.last_skip_reason(), SkipReason::EmptyPack);
    }

    #[test]
    fn leaf_pools_skips_empty_leaf_directories() {
        // 主题：M3 —— 空叶子目录不进抽图池（注释与文档写「且非空」，实现必须一致）。
        let recursive = BTreeMap::from([
            ("3/12/2/7".into(), sset(&["a1"])),
            ("3/12/2/8".into(), sset(&[])),
            ("3/12/2".into(), sset(&["container-img"])),
        ]);
        let pools = leaf_pools(&recursive, cfg().grid());
        assert!(pools.contains_key("3/12/2/7"));
        assert!(!pools.contains_key("3/12/2/8"), "空叶子不得进池");
        assert!(!pools.contains_key("3/12/2"), "容器目录不得进池");
        // 空叶子也不成为精确目标：发色 8 的目录为空 → 放宽到有图的 3/12/2/7。
        let mut rule = Standard4Rule::new(&recursive, &cfg());
        let img = rule.pick(&player("r-1", "3", "12", "2", "8"), true).unwrap();
        assert_eq!(img.dir, "3/12/2/7");
        assert_eq!(rule.stats()[1], ("relaxed_hit", 1));
    }

    #[test]
    fn pick_counts_all_free_as_pack_fallback_and_skips_redundant_levels() {
        // 主题：L2 —— 四维全自由直接按全池层计数（不误记 exact_hit / 不白跑放宽级）；
        // 缺维度导致自由维集合不变的放宽级被跳过。
        let pools = BTreeMap::from([("3/12/2/7".into(), sset(&["a1"]))]);
        let mut rule = Standard4Rule::new(&pools, &cfg());
        let mut all_missing = player("r-all", "", "", "", "");
        all_missing.detailed = None;
        let img = rule.pick(&all_missing, true).unwrap();
        assert_eq!(img.dir, "3/12/2/7");
        assert_eq!(
            rule.stats(),
            vec![("exact_hit", 0), ("relaxed_hit", 0), ("pack_fallback", 1)],
            "四维全自由就是全池层，不得算成 exact_hit"
        );

        // 缺肤色 + 目标种族不存在：放宽链里「放宽肤色」一级是空转（肤色本已自由），跳过；
        // 最终落到全池层，计入 pack_fallback 而非 relaxed_hit。
        let other = BTreeMap::from([("4/0/0/5".into(), sset(&["b1"]))]);
        let mut rule = Standard4Rule::new(&other, &cfg());
        let mut no_eth = player("r-miss", "3", "0", "2", "7");
        no_eth.detailed = None;
        let img = rule.pick(&no_eth, true).unwrap();
        assert_eq!(img.dir, "4/0/0/5");
        assert_eq!(
            rule.stats(),
            vec![("exact_hit", 0), ("relaxed_hit", 0), ("pack_fallback", 1)]
        );
    }

    #[test]
    fn first_plus_count_256_keeps_code_255_in_domain() {
        // 主题：L1 —— First+Count==256 合法，码 255 必须仍在域内（不能被 u8 饱和吃掉）。
        let mut c = cfg();
        c.code_domains.hair_color = CodeAxis { first: 1, count: 255 };
        c.normalize();
        c.validate().unwrap();
        assert_eq!(c.code_domains.hair_color.end(), 256);
        assert!(c.grid().accepts("3/12/2/255"));
        assert!(!c.grid().accepts("3/12/2/256"));
        assert!(!c.grid().accepts("3/12/2/0"), "发色首码仍是 1");
        assert_eq!(c.grid().codes("3/12/2/255"), Some(vec![3, 12, 2, 255]));
        assert_eq!(
            code_dir(&player("r-1", "3", "12", "2", "255"), &c.code_domains).as_deref(),
            Some("3/12/2/255")
        );
    }

    #[test]
    fn code_dir_matches_pick_vocabulary() {
        // 主题：AI 存图默认落点与抽图目录同一口径（四码齐全且具体才有目录；缺肤色等仍 None）。
        let d = cfg().code_domains;
        assert_eq!(
            code_dir(&player("r-1", "3", "12", "2", "7"), &d).as_deref(),
            Some("3/12/2/7")
        );
        let mut basic = player("r-2", "3", "12", "2", "7");
        basic.detailed = None;
        assert_eq!(code_dir(&basic, &d), None, "没有肤色码就没有四码目录");
        assert_eq!(code_dir(&player("r-3", "11", "12", "2", "7"), &d), None);
        assert_eq!(code_dir(&player("r-4", "3", "20", "2", "7"), &d), None);
        assert_eq!(code_dir(&player("r-5", "3", "12", "6", "7"), &d), None);
        // 发色码 1 = 未知：不落 `*/1`、也不落 `_generated` 根 —— 从合法码域（2–19）随机挑一个码。
        let unknown = player("r-6", "3", "12", "2", "1");
        for _ in 0..30 {
            let dir = code_dir(&unknown, &d).expect("发色未知也应有四码目录，不落根");
            let seg: Vec<&str> = dir.split('/').collect();
            assert_eq!(&seg[..3], ["3", "12", "2"]);
            let code: u8 = seg[3].parse().unwrap();
            assert!((2..=19).contains(&code), "随机发色码应是可生成的合法颜色，实际 {code}");
        }
        // 同一次生成已定下的发色码（提示词渲染挑出的那个）传入后直接使用，不再随机：
        // 提示词色名与目录第四段来自同一个值。
        assert_eq!(
            code_dir_with_hair_color(&unknown, &d, Some(7)).as_deref(),
            Some("3/12/2/7")
        );
        // 非法覆盖（1 哨兵 / 越域）不得拿来拼目录 → 回落随机合法码。
        for bad in [1u8, 0, 20] {
            let dir = code_dir_with_hair_color(&unknown, &d, Some(bad)).unwrap();
            let code: u8 = dir.rsplit('/').next().unwrap().parse().unwrap();
            assert!((2..=19).contains(&code), "非法覆盖 {bad} 应被忽略，实际 {dir}");
        }
        // 名单发色已知时覆盖仍优先（模板把该码映射成「未知」再随机时，提示词与目录仍一致）。
        assert_eq!(
            code_dir_with_hair_color(&player("r-6b", "3", "12", "2", "3"), &d, Some(7)).as_deref(),
            Some("3/12/2/7")
        );
        // 0 与 20 越域、空串仍按四码不全处理 → None（落 `_generated` 根）。
        assert_eq!(code_dir(&player("r-7", "3", "12", "2", "0"), &d), None);
        assert_eq!(code_dir(&player("r-8", "3", "12", "2", "20"), &d), None);
        assert_eq!(code_dir(&player("r-9", "3", "12", "2", ""), &d), None);
        // 光头（发长 0）仍带发色码：四码齐全时照常拼出 `.../0/<发色>`。
        assert_eq!(
            code_dir(&player("r-10", "3", "12", "0", "7"), &d).as_deref(),
            Some("3/12/0/7")
        );
    }

    #[test]
    fn sentinel_check_uses_pure_digit_rule_like_parse_code() {
        // 主题：L1 回归 —— 未知哨兵判定与 `parse_code` 同为「纯数字」口径：
        // `"+1"` 不是数字码，不得被当成发色未知哨兵去随机挑码（应落 `_generated` 根），
        // 而 `" 1 "`（可 trim）与 `"01"`（前导零按数值 1）仍是未知哨兵。
        let d = cfg().code_domains;
        assert_eq!(parse_digits("+1"), None);
        assert_eq!(parse_digits(" 1 "), Some(1));
        assert_eq!(parse_digits("01"), Some(1));
        assert_eq!(parse_digits("1.0"), None);
        assert_eq!(parse_digits(""), None);
        // "+1"：抽图侧该维是 None（自由维），落点侧不得随机挑色码 → 无四码目录（落 `_generated` 根）。
        let plus_one = player("r-1", "3", "12", "2", "+1");
        assert_eq!(codes_of(&plus_one, &d)[3], None);
        assert_eq!(
            code_dir(&plus_one, &d),
            None,
            "\"+1\" 不是纯数字码，不得当成未知哨兵随机落目录"
        );
        // " 1 " 与 "01"：trim / 前导零按数值 1 处理 → 未知哨兵照常随机挑一个合法发色码。
        for raw in [" 1 ", "01"] {
            let dir = code_dir(&player("r-2", "3", "12", "2", raw), &d)
                .expect("纯数字写法 1 仍是未知哨兵，应随机挑码落四码目录");
            let code: u8 = dir.rsplit('/').next().unwrap().parse().unwrap();
            assert!((2..=19).contains(&code), "实际 {dir}");
        }
        // 显式覆盖码照旧优先（与哨兵判定互不影响）。
        assert_eq!(
            code_dir_with_hair_color(&plus_one, &d, Some(7)).as_deref(),
            Some("3/12/2/7")
        );
    }

    #[test]
    fn unknown_hair_color_generation_prompt_and_dir_share_one_choice() {
        // 主题：发色未知（hair_color=1）时，提示词渲染挑出的发色码与存图路径共用同一个值。
        // 提示词里的色名必须就是该码在模板色卡里的名字，目录第四段就是该码（图与目录一致）。
        let c4 = cfg();
        let img_cfg = crate::image_ai::Config::builtin();
        let tpl = img_cfg
            .templates
            .iter()
            .find(|t| t.id == "default")
            .expect("内置默认模板");
        let rec = player("r-1", "3", "12", "2", "1");
        let (vars, code) = crate::image_ai::build_vars_with_hair_color_axis(
            &rec,
            tpl,
            c4.code_domains.hair_color,
        );
        let code = code.expect("发色未知应挑出合法发色码");
        assert_ne!(code, 1);
        assert_eq!(
            vars["hairColor"],
            tpl.pools.hair_color[&code.to_string()],
            "提示词发色名必须来自同一个码"
        );
        assert!(
            vars["hairStyle"].starts_with(&format!("一头{}，", vars["hairColor"])),
            "发型出口使用同一个发色：{}",
            vars["hairStyle"]
        );
        let expected = format!("3/12/2/{code}");
        assert_eq!(
            code_dir_with_hair_color(&rec, &c4.code_domains, Some(code)).as_deref(),
            Some(expected.as_str()),
            "存图目录第四段必须就是提示词选中的那个发色码"
        );
    }

    #[test]
    fn hair_color_one_is_unknown_free_dimension_not_exact_dir_one() {
        // 主题：发色码 1（未知）→ 该维自由，可从任意发色目录取值，精确命中不再以 `*/1` 为目标。
        let pools: BTreeMap<String, BTreeSet<String>> = BTreeMap::from([
            ("3/12/2/7".into(), sset(&["c7"])),
            ("3/12/2/1".into(), sset(&["c1"])),
        ]);
        let rule = Standard4Rule::new(&pools, &cfg());
        // 取码：hair_color=1 被当成缺失/自由维。
        let codes = codes_of(&player("r-1", "3", "12", "2", "1"), &cfg().code_domains);
        assert_eq!(codes, [Some(3), Some(12), Some(2), None]);
        // 第 0 级匹配：固定种族/肤色/发长，发色维任取 → 3/12/2/1 与 3/12/2/7 都在候选里。
        let matched = rule.matching(&codes, &[]);
        assert_eq!(matched, sset(&["3/12/2/1", "3/12/2/7"]));
        // 即使 `*/1` 也在池里，命中也不锁定 `*/1`：只留 `*/7` 时照样在第 0 级直中（计入 exact_hit），
        // 说明发色 1 走的是自由维而不是「目标目录 */1」。
        let only_other: BTreeMap<String, BTreeSet<String>> =
            BTreeMap::from([("3/12/2/7".into(), sset(&["c7"]))]);
        let mut rule = Standard4Rule::new(&only_other, &cfg());
        let img = rule.pick(&player("r-2", "3", "12", "2", "1"), true).unwrap();
        assert_eq!(img.dir, "3/12/2/7");
        assert_eq!(
            rule.stats(),
            vec![("exact_hit", 1), ("relaxed_hit", 0), ("pack_fallback", 0)]
        );
        // 发色已知（7）但目标目录缺失时，放宽发色可从任意发色目录（含历史槽位 `*/1`）取图。
        let mut rule = Standard4Rule::new(
            &BTreeMap::from([("3/12/2/1".into(), sset(&["c1"]))]),
            &cfg(),
        );
        let img = rule.pick(&player("r-3", "3", "12", "2", "7"), true).unwrap();
        assert_eq!(img.dir, "3/12/2/1");
        assert_eq!(rule.stats()[1], ("relaxed_hit", 1));
    }

    #[test]
    fn bald_hair_length_zero_still_carries_hair_color() {
        // 主题：发长码 0（光头）不特殊处理 —— 目录仍按 `种族/肤色/0/发色` 定位，
        // 发色维不因光头被跳过，放宽顺序也照常先发色后发长。
        let cfg0 = cfg();
        let pools: BTreeMap<String, BTreeSet<String>> = BTreeMap::from([
            ("3/12/0/7".into(), sset(&["bald7"])),
            ("3/12/0/1".into(), sset(&["bald1"])),
            ("3/12/1/7".into(), sset(&["h1c7"])),
        ]);
        // ① 光头 + 发色 7 → 精确命中 3/12/0/7（若错误跳过发色维，可能落到其它发色/发长目录）。
        let mut rule = Standard4Rule::new(&pools, &cfg0);
        let img = rule.pick(&player("r-1", "3", "12", "0", "7"), true).unwrap();
        assert_eq!(img.dir, "3/12/0/7");
        // ② 光头 + 发色 1（未知）→ 发色维自由，可从 0/<任意发色> 取图（这里是 0/7 与 0/1）。
        let codes = codes_of(&player("r-2", "3", "12", "0", "1"), &cfg0.code_domains);
        assert_eq!(codes, [Some(3), Some(12), Some(0), None]);
        let matched = rule.matching(&codes, &[]);
        assert_eq!(matched, sset(&["3/12/0/7", "3/12/0/1"]));
        // ③ 放宽顺序：3/12/0/7 不存在时先放宽发色（同级发长 0、任意发色），
        //    不会越到发长 1 的 3/12/1/7 去。
        let no_exact: BTreeMap<String, BTreeSet<String>> = BTreeMap::from([
            ("3/12/0/2".into(), sset(&["bald2"])),
            ("3/12/1/7".into(), sset(&["h1c7"])),
        ]);
        let mut rule = Standard4Rule::new(&no_exact, &cfg0);
        let img = rule.pick(&player("r-3", "3", "12", "0", "7"), true).unwrap();
        assert_eq!(img.dir, "3/12/0/2", "光头照样保留发长 0，先放宽发色");
    }

    #[test]
    fn formal_pool_image_collected_once_and_generated_dir_excluded() {
        // 主题：正式四段目录里的生成图进入抽图池（每个文件只收一次），生成区 `_generated`
        // 仍被判定与抽图池整棵排除。
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("3/12/2/7")).unwrap();
        std::fs::write(dir.path().join("3/12/2/7/a1.png"), b"png").unwrap();
        std::fs::write(dir.path().join("3/12/2/7/u1_1.png"), b"png").unwrap();
        std::fs::create_dir_all(dir.path().join("_generated/3/12/2/7")).unwrap();
        std::fs::write(dir.path().join("_generated/3/12/2/7/u1_1.png"), b"png").unwrap();
        let root = dir.path().to_str().unwrap();
        let scan = crate::facepack_scanner::scan_pack(root).unwrap();
        assert_eq!(
            scan.recursive_pools["3/12/2/7"],
            sset(&["a1", "u1_1"]),
            "正式目录里的两张图各收一次"
        );
        let cfg = RuleConfig::builtin();
        let pools = leaf_pools(&scan.recursive_pools, cfg.standard4.grid());
        assert_eq!(pools["3/12/2/7"].len(), 2);
        assert!(!pools.contains_key("_generated/3/12/2/7"), "生成区不得进抽图池");
        let layout = crate::facepack_scanner::classify_scan(&scan, &cfg.dir_specs());
        assert_eq!(
            layout,
            crate::facepack_scanner::PackLayout::Standard { standard: 4, complete: false }
        );
        let mut rule = crate::templates::for_layout(layout, &scan, &cfg);
        let img = rule.pick(&player("r-1", "3", "12", "2", "7"), true).unwrap();
        assert_eq!(img.dir, "3/12/2/7");
        assert!(["a1", "u1_1"].contains(&img.stem.as_str()));
    }

    #[test]
    fn standard4_rule_file_registration() {
        // 主题：登记表项与路径遵循 standardN.json 主轴（命令层只查这张表）。
        let rf = rule_file();
        assert_eq!(rf.name, "standard4");
        let data = tempfile::tempdir().unwrap();
        assert_eq!((rf.path)(data.path()).file_name().unwrap(), "standard4.json");
    }

    #[test]
    fn real_shape_pack_scans_classifies_and_picks_code_dirs() {
        // 主题：真实磁盘形态的端到端 —— 四码目录 + AI 生成区，scan → classify → pick 全链。
        let dir = tempfile::tempdir().unwrap();
        for (sub, stem) in [("3/12/2/7", "a1"), ("3/12/2/9", "b1"), ("9/1/1/5", "c1")] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
            std::fs::write(dir.path().join(sub).join(format!("{stem}.png")), b"png").unwrap();
        }
        // 生成区结构上长得和四码目录一样：既不参与判定，也不得进抽图池。
        std::fs::create_dir_all(dir.path().join("_generated/3/12/2/7")).unwrap();
        std::fs::write(dir.path().join("_generated/3/12/2/7/gen1.png"), b"png").unwrap();
        let root = dir.path().to_str().unwrap();
        let scan = crate::facepack_scanner::scan_pack(root).unwrap();
        let cfg = RuleConfig::builtin();
        let specs = cfg.dir_specs();
        let layout = crate::facepack_scanner::classify_scan(&scan, &specs);
        assert_eq!(
            layout,
            crate::facepack_scanner::PackLayout::Standard { standard: 4, complete: false },
            "四码目录 + 生成区的包应判为标准四"
        );
        let mut rule = crate::templates::for_layout(layout, &scan, &cfg);
        // 四码齐全：只从 3/12/2/7 取图，且绝不取生成区里的图。
        let img = rule.pick(&player("r-1", "3", "12", "2", "7"), true).unwrap();
        assert_eq!(img.dir, "3/12/2/7");
        assert_eq!(img.stem, "a1");
        // 发色码没建（3/12/2/3 不存在）→ 放宽发色后仍在 3/12/2/* 内（同肤色同发长，发色任取）。
        let img = rule.pick(&player("r-2", "3", "12", "2", "3"), true).unwrap();
        assert!(img.dir.starts_with("3/12/2/"), "应放宽到同发长目录：{img:?}");
    }
}
