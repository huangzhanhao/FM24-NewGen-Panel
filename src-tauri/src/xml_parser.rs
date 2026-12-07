//! config.xml 读写：模板 + 行级正则替换（自旧版 core/XmlParser.py 移植）。
//!
//! config.xml 是 FM 认的「头像映射表」，每行形如：
//!   <record from="种族目录/图片名" to="graphics/pictures/person/<UID>/portrait"/>
//! 即「把某张图片用于某个 UID 的球员头像」。本模块负责全量生成、整体解析、单行替换与滚动备份。
//!
//! 【日志】本模块全是无状态的纯函数，不自带 Logger，故经全局 log 门面直接记录（模块名 xml，
//! 由官方插件分发给 stdout / 滚动文件 / 内存缓冲 → 前端日志面板）。
//! 口径与 face_mapper 一致：**只记上层看不到的内部信息**，不与调用方的阶段日志重复
//! （「写入 N 条映射」「读取快照完成 N 条」等已由 replace_flow / commands 记录，此处不再复述）——
//! 于是这里只留三类线索：畸形映射行的丢弃数、备份的创建与轮转清理、单人替换落空的具体原因。
use crate::assets::CONFIG_TEMPLATE;
use crate::json_store::write_atomic;
use crate::rtf_scanner::NEWGEN_UID_PREFIX;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// 一条映射：某 UID 的球员 → 某种族目录下的某张图片。同样 camelCase 序列化给前端。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MappingEntry {
    pub uid: String,       // 球员 UID（可能带 r- 前缀）
    pub ethnicity: String, // 种族/国籍目录名（如 SpanMed）
    pub image: String,     // 图片名（不含扩展名）
}

// 从 config.xml 行中提取 from/to 两个值的正则。
// Python 版用 lookbehind（后顾断言）；Rust regex 不支持，改为整行捕获组（匹配语义等价）。
// 捕获组 1 = from 的内容（种族/图片）；捕获组 2 = UID（(?:r-)? 表示 r- 前缀可有可无）。
static RECORD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"from="([^"]+)" to="graphics/pictures/person/((?:r-)?\d{4,})/portrait""#).unwrap()
});

/// 写前备份的保留份数：`config_backup_*.xml`（头像包目录）与 `<快照词干>_backup_*.xml`
///（`.user/<存档>/`）同一口径，均最多保留最近 10 份。
/// 【为什么是 10】「还原替换」是沿备份链一次退一格，链上每一份就是可退的一步；
/// 第 1 次点还原还要自己压一份栈（会把最老那份挤掉），故 5 份时实际只能退 4 步、10 份给到 9 步。
/// 上限不能无限大：config.xml 单份可达数 MB，份数 × 头像包目录数会线性吃盘。
const BACKUP_KEEP: usize = 10;

/// config.xml 的 from 值：平铺（ethnicity 空）只写图名，否则 "种族/图名"。
pub fn record_from(ethnicity: &str, image: &str) -> String {
    if ethnicity.is_empty() {
        image.to_string()
    } else {
        format!("{ethnicity}/{image}")
    }
}

/// 一条映射的完整记录行（写入与逐行替换共用的唯一格式）。
fn record_line(uid: &str, pack: &str, image: &str) -> String {
    format!(
        r#"<record from="{}" to="graphics/pictures/person/{uid}/portrait"/>"#,
        record_from(pack, image)
    )
}

/// 解析 config.xml → 有序条目列表（保留文件里的出现顺序，不做去重）。
/// 【何时用】「快照预览」要展示快照的完整映射清单；按 UID 查找的场景用 parse_xml。
pub fn parse_xml_entries(path: &Path) -> Result<Vec<MappingEntry>, String> {
    parse_xml_entries_progress(path, &mut |_, _| {})
}

/// 映射行的行首标记：既是进度分母的计数口径，也是 `RECORD_RE` 的必需前缀。
///
/// 【为什么要单独给分母】`captures_iter` 是懒迭代器，不先拿到总数就没有分母。原先写作
/// `RECORD_RE.find_iter(&text).count()` —— 那是**第二趟完整正则匹配**，15 万行的大表约占总解析
/// 耗时的三成。本标记是 `RECORD_RE` 里的硬性字面片段（`from="`），所以 `text.matches(...)` 的计数
/// **≥ 真实匹配数**：分母偏大只会让进度条提前停在区间内（紧随其后就是下一阶段的锚点，仍单调），
/// 绝不会因为分母偏小而让计数越界。`matches` 走 memchr，比跑一遍正则快得多。
/// 【口径同步】它与 `RECORD_RE` 必须一致；`parse_xml_entries_progress_reports_exact_total` 测试守着这条。
const RECORD_MARK: &str = "<record from=\"";

/// 同 `parse_xml_entries`，额外把「已解析第 n 条 / 共 total 条」上报给进度回调（「读取快照」状态栏进度用）。
pub fn parse_xml_entries_progress(
    path: &Path,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Vec<MappingEntry>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("读取 config.xml 失败: {e}"))?;
    let total = text.matches(RECORD_MARK).count(); // 进度分母（计数口径见 RECORD_MARK 的说明）
    let mut done = 0usize;
    let mut entries = Vec::new();
    for cap in RECORD_RE.captures_iter(&text) {
        done += 1;
        progress(done, total); // 逐条上报（订阅方按百分比去重后才 emit，不会刷爆 IPC）

        // from 的内容为相对路径："SpanMed/img1"（标准二）、"img1"（标准一平铺）、
        // "子目录/孙目录/图名"（Unknown 嵌套）。最后一段是图名，其余整体为相对目录。
        // 【为什么用 rsplit_once 而不是 split('/').collect() + join("/")】后者每行先建一个 Vec、
        // 再建一个新 String（15 万行 = 30 万次额外分配）；前者只从右切一次、只建两个 String，
        // 语义完全等价（含 "a/" → ("a","")、"/x" → ("","x") 这些边界）。
        let from = &cap[1];
        let (eth, img) = match from.rsplit_once('/') {
            Some((dir, name)) => (dir.to_string(), name.to_string()),
            None => (String::new(), from.to_string()),
        };
        entries.push(MappingEntry {
            uid: cap[2].to_string(),
            ethnicity: eth,
            image: img.to_string(),
        });
    }
    // 【分母 vs 实得】RECORD_MARK 是 RECORD_RE 里的字面片段，故恒有 total ≥ entries.len()；差值就是
    // 「行首形似映射行、却没被正则接受」的行（to 不是 person/<UID>/portrait、UID 不足 4 位、缺右引号等），
    // 它们被静默跳过。上层只拿到「N 条映射」这个数字，看不出文件里混着不合法内容——
    // 这条 WARNING 是唯一线索，用户可据此定位并手工修正 config.xml（而非「少了几个头像」无从下手）。
    // 等于时不记：那才是正常文件（否则「读取快照完成：N 条」刚打完又来一条，纯噪声）。
    if total > entries.len() {
        log::warn!(
            target: "xml",
            "config.xml 有 {} 行行首是 <record from=\" 但未匹配到头像映射格式（共 {} 行候选），已跳过：{}",
            total - entries.len(), total, path.display()
        );
    }
    Ok(entries)
}

/// 解析 config.xml → {uid: entry}（用字典按 UID 快速查找；同 UID 重复行保留最后一条）。
pub fn parse_xml(path: &Path) -> Result<HashMap<String, MappingEntry>, String> {
    parse_xml_progress(path, &mut |_, _| {})
}

/// 同 `parse_xml`，额外把「已解析第 n 条 / 共 total 条」上报给进度回调
/// （替换流水线按 Preserve/Overwrite 读现有 config.xml 时用）。
/// 【为何委托给 entries 版】两者本就是同一趟解析，只是最后收成字典还是保留顺序；
/// 摊开写第二遍会把「先数一遍拿分母」的口径复制一份，容易两处走偏。
pub fn parse_xml_progress(
    path: &Path,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<HashMap<String, MappingEntry>, String> {
    Ok(parse_xml_entries_progress(path, progress)?
        .into_iter()
        .map(|e| (e.uid.clone(), e))
        .collect())
}

/// 全量覆写 config.xml（对等旧版 write_xml：模板 [players] 占位替换）。
/// 【何时用】批量替换时，把全部映射一次性重新生成 config.xml。
pub fn write_xml(data: &[MappingEntry], img_dir: &Path, save_backup: bool) -> Result<(), String> {
    let config_path = img_dir.join("config.xml");
    // 需要备份且已有旧文件时，先滚动备份。
    if save_backup && config_path.is_file() {
        backup_rotation(&config_path, img_dir)?;
    }
    // 把每条映射拼成一行 <record .../>。record_from 对非空 ethnicity 输出与旧版逐字节一致。
    let lines: Vec<String> = data
        .iter()
        .map(|m| record_line(&m.uid, &m.ethnicity, &m.image))
        .collect();
    // 与 v1 输出逐字节一致：行间 16 空格缩进。把模板里的 [players] 占位符换成所有行。
    let xml = CONFIG_TEMPLATE.replace("[players]", &lines.join("\n                "));
    // 【原子写】config.xml 是头像包里唯一的映射表，`fs::write` 的截断覆写一旦被中断
    // （关窗、崩溃、磁盘满）就是半截文件，FM 读不到 → 整包球员全员无脸；能否救回只看
    // 用户有没有开「写前备份」。走全项目统一的 tmp+rename（见 json_store::write_atomic）。
    write_atomic(&config_path, xml).map_err(|e| format!("写入 config.xml 失败: {e}"))?;
    Ok(())
}

/// 只替换匹配 UID 的那一行（对等旧版 single_replacement_in_xml）。返回是否命中。
/// 【何时用】「单人微调」功能：不改其他行，只把某个 UID 换成新图片。
/// `insert_missing=true` 时，整表没有该 UID 就**追加一条新记录**（「保存并替换」用它把
/// 生成图落进还没有映射的球员）；其余路径传 false，未命中即原样返回，不改文件。
pub fn single_replacement(
    uid: &str,
    pack: &str,  // 新图片所在种族目录
    image: &str, // 新图片名
    img_dir: &Path,
    save_backup: bool,
    insert_missing: bool,
) -> Result<bool, String> {
    let config_path = img_dir.join("config.xml");
    if !config_path.is_file() {
        // 上层拿到的只有 false，与「UID 不存在」同形；把「文件压根没有」这个不同原因单独留痕，
        // 否则用户只看到「单人微调没反应」，而命令层那条 INFO 日志会误报成「换脸成功」。
        log::warn!(
            target: "xml",
            "单人替换跳过：头像包内没有 config.xml，无从改起（{}）",
            config_path.display()
        );
        return Ok(false); // 没有 config.xml，无从替换，返回未命中
    }
    let text = fs::read_to_string(&config_path).map_err(|e| e.to_string())?;
    // target 是要定位的片段（根据 UID 拼出）；new_line 是替换后的完整行（record_from 兼容平铺 pack=""）。
    let target = format!(r#"to="graphics/pictures/person/{uid}/portrait""#);
    let new_line = record_line(uid, pack, image);
    let out = match replace_line_in_text(&text, &target, &new_line) {
        Some(out) => out,
        None => {
            if !insert_missing {
                // 文件在、但整表没有该 UID 的映射行（多为 UID 填错，或该球员本就不在本次映射里）。
                // 不改文件、也不打备份：原来这条路径会照样重写整份文件，还白占一个备份轮转槽位，
                // 同时命令层那条「单人换脸 X → Y」的 INFO 会误报成改成了。
                log::warn!(
                    target: "xml",
                    "单人替换未命中：config.xml 中没有 UID {uid} 的映射行，文件未改动（{}）",
                    config_path.display()
                );
                return Ok(false);
            }
            // 追加一条：生成图要落进还没有映射的球员时走这里。
            let Some(appended) = append_record_line(&text, &new_line) else {
                log::warn!(
                    target: "xml",
                    "无法新增映射：config.xml 找不到 </list> / </records> 结束标签（{}）",
                    config_path.display()
                );
                return Ok(false);
            };
            if save_backup {
                backup_rotation(&config_path, img_dir)?;
            }
            write_atomic(&config_path, appended).map_err(|e| e.to_string())?;
            log::info!(
                target: "xml",
                "config.xml 中没有 UID {uid} 的映射行，已新增一条：{new_line}（{}）",
                config_path.display()
            );
            return Ok(true);
        }
    };
    if save_backup {
        backup_rotation(&config_path, img_dir)?;
    }
    write_atomic(&config_path, out).map_err(|e| e.to_string())?;
    Ok(true)
}

/// 在文本里定位 `target` 片段所在的第一处命中行，整行换成 `new_line`（沿用该行原有的换行风格）；
/// 未命中返回 None。single_replacement（单条，文件级）用。
///
/// 【逐行原样复制，只换命中的那一行】不能用 `text.lines()` + `join("\n")`：lines() 会把 CRLF
/// 里的 \r 剥掉，重排时整份文件就从 CRLF 变成 LF——那是一次与「换一张脸」毫无关系的全文改写。
/// split_inclusive 连行尾一起吃下来，未命中的行按原始字节回填，末行没有换行符也照旧。
fn replace_line_in_text(text: &str, target: &str, new_line: &str) -> Option<String> {
    let mut replaced = false;
    let mut out = String::with_capacity(text.len());
    for raw in text.split_inclusive('\n') {
        let line = raw.trim_end_matches(['\r', '\n']);
        if !replaced && line.contains(target) {
            out.push_str(new_line);
            out.push_str(&raw[line.len()..]); // 沿用这一行原本的换行风格（\r\n / \n / 行尾无换行）
            replaced = true;
        } else {
            out.push_str(raw);
        }
    }
    replaced.then_some(out)
}

/// 在一段文本里找第一个命中映射表的 `to=".../uid/portrait"` 属性，返回 (uid, 该 uid 的最后一条新记录行)。
/// 只做切片查找，不分配；`targets` 的 key 就是完整属性串（含两侧引号），与旧实现 `line.contains(target)` 同口径。
fn first_target<'a>(
    text: &str,
    targets: &'a HashMap<String, (&'a str, String)>,
) -> Option<(&'a str, &'a str)> {
    let mut search = 0;
    while let Some(rel) = text[search..].find("to=\"") {
        let start = search + rel;
        let value_start = start + 4; // "to=\"" 的长度
        let Some(end_rel) = text[value_start..].find('"') else { return None };
        let end = value_start + end_rel + 1; // 含结尾引号
        if let Some((uid, new_line)) = targets.get(&text[start..end]) {
            return Some((*uid, new_line.as_str()));
        }
        search = end;
    }
    None
}

/// 改一行：把行内**每一个**命中本批次目标的 `<record …/>` 元素整段换成新记录行，
/// 其余内容（前导缩进、同一行上的其他映射、行尾空白）逐字节保留；没有目标返回 None。
///
/// 【为什么按元素改而不是整行替换】正常文件一行一条记录，两种做法结果逐字节相同；
/// 但手工编辑过的文件可能把多条记录挤在一行——整行替换会把同行的其他映射一起删掉，
/// 而「只认第一条、剩下的当缺失追加」又会在表尾造出同一 UID 的重复记录。
/// 按元素改则各改各的，一条记录都不牵连。
fn rewrite_line<'a>(
    line: &str,
    targets: &'a HashMap<String, (&'a str, String)>,
    found: &mut HashSet<&'a str>,
) -> Option<String> {
    const OPEN: &str = "<record";
    let mut out = String::with_capacity(line.len());
    let mut cursor = 0; // line 已复制到哪一位
    let mut search = 0;
    let mut hit = false;
    while let Some(rel) = line[search..].find(OPEN) {
        let start = search + rel;
        let after = &line[start + OPEN.len()..];
        // 只认 `<record …/>` 元素本身；`<records>` 这类容器标签跳过（名字前缀相同）。
        if !(after.starts_with(' ') || after.starts_with('\t') || after.starts_with('>') || after.starts_with('/')) {
            search = start + OPEN.len();
            continue;
        }
        let Some(end_rel) = line[start..].find("/>") else { break };
        let end = start + end_rel + 2; // 含 "/>"
        if let Some((uid, new_line)) = first_target(&line[start..end], targets) {
            if found.insert(uid) {
                out.push_str(&line[cursor..start]);
                out.push_str(new_line);
                cursor = end;
                hit = true;
            }
        }
        search = end;
    }
    if !hit {
        return None;
    }
    out.push_str(&line[cursor..]);
    Some(out)
}

/// 批量改写 config.xml：一次读入，**一遍**扫描改行，缺失 UID 统一插入一次，**一次**备份、**一次**写回。
/// 【为什么不是逐条 replace_line_in_text】那样每条都要复制整份文本（O(N×F)，10 MB × 500 条
/// 即 GB 级内存拷贝与数百次大字符串分配）；这里先建 uid → 目标行映射，再逐行查表改写，
/// 缺失项合并成一块插入。总复杂度 O(F + N)，内存只多一份输出串（加一次插入复制）。
/// 【语义与逐条一致】同一 UID 重复出现时按最后一次的映射写；文件中重复出现只改第一处；
/// 缺失项按首次出现顺序追加；返回与 `entries` 同序的 true/false（true = 命中改写或已追加）。
pub fn replace_many_lines(
    img_dir: &Path,
    entries: &[(String, String, String)], // (uid, pack, image)
    save_backup: bool,
) -> Result<Vec<bool>, String> {
    // 空批次先返回：不必为「什么都不改」读一遍几十 MB 的 config.xml。
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let config_path = img_dir.join("config.xml");
    if !config_path.is_file() {
        log::warn!(
            target: "xml",
            "批量替换跳过：头像包内没有 config.xml，无从改起（{}）",
            config_path.display()
        );
        return Ok(entries.iter().map(|_| false).collect());
    }
    let text = fs::read_to_string(&config_path).map_err(|e| e.to_string())?;
    // 建表：target → (uid, 最后一条新记录行)；同时记录 uid 首次出现顺序（追加顺序）与最后映射。
    let mut targets: HashMap<String, (&str, String)> = HashMap::with_capacity(entries.len());
    let mut first_order: Vec<&str> = Vec::new();
    let mut last: HashMap<&str, (&str, &str)> = HashMap::with_capacity(entries.len());
    for (uid, pack, image) in entries {
        let uid = uid.as_str();
        if !last.contains_key(uid) {
            first_order.push(uid);
        }
        last.insert(uid, (pack.as_str(), image.as_str()));
        let target = format!(r#"to="graphics/pictures/person/{uid}/portrait""#);
        targets.insert(target, (uid, record_line(uid, pack, image)));
    }
    // 追加的缩进/换行取「批次前」原文件的风格；后续改行不改变结束标签，故插入点仍成立。
    let append_style = append_style(&text);
    // 一遍扫描：行内每个命中目标各改一处（同一 UID 只改第一次出现，见 rewrite_line）。
    let mut out = String::with_capacity(text.len());
    let mut found: HashSet<&str> = HashSet::with_capacity(entries.len());
    for raw in text.split_inclusive('\n') {
        let line = raw.trim_end_matches(['\r', '\n']);
        if let Some(rewritten) = rewrite_line(line, &targets, &mut found) {
            out.push_str(&rewritten);
            out.push_str(&raw[line.len()..]); // 沿用该行原本的换行风格
            continue;
        }
        out.push_str(raw);
    }
    // 缺失 UID：按首次出现顺序合并成一块，一次插入；找不到结束标签则全部记未命中（与旧实现一致）。
    let missing: Vec<&str> = first_order
        .iter()
        .copied()
        .filter(|uid| !found.contains(uid))
        .collect();
    let mut appended_ok = true;
    if !missing.is_empty() {
        let new_lines: Vec<String> = missing
            .iter()
            .map(|uid| {
                let (pack, image) = last.get(*uid).expect("missing uid 必在 last 表中");
                record_line(uid, pack, image)
            })
            .collect();
        match append_style {
            Some((indent, nl)) => {
                let refs: Vec<&str> = new_lines.iter().map(String::as_str).collect();
                match insert_record_lines(&out, &refs, &indent, nl) {
                    Some(t) => out = t,
                    None => appended_ok = false,
                }
            }
            None => appended_ok = false,
        }
    }
    // 结果按原 entries 顺序：命中改写的、以及（成功追加的）缺失 UID 都为 true。
    let mut ok = found;
    if appended_ok {
        ok.extend(missing.iter().copied());
    }
    let changed = !ok.is_empty();
    let results = entries
        .iter()
        .map(|(uid, _, _)| ok.contains(uid.as_str()))
        .collect();
    if changed {
        if save_backup {
            backup_rotation(&config_path, img_dir)?;
        }
        write_atomic(&config_path, out).map_err(|e| e.to_string())?;
    }
    Ok(results)
}

/// 追加插入的排版信息：缩进沿用最后一条 `<record …/>`，换行沿用文件现有风格（CRLF 保持 CRLF）。
/// 找不到结束标签（`</list>` / `</records>`）返回 None —— 调用方按未命中处理，绝不盲写。
fn append_style(text: &str) -> Option<(String, &'static str)> {
    let anchor = text
        .rfind("</list>")
        .or_else(|| text.rfind("</records>"))?;
    let line_start = text[..anchor].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let indent = text[..line_start]
        .rsplit('\n')
        .find_map(|line| {
            let line = line.trim_end_matches('\r');
            let body = line.trim_start();
            (body.starts_with("<record ") && body.ends_with("/>"))
                .then(|| line[..line.len() - body.len()].to_string())
        })
        .unwrap_or_else(|| "                ".to_string());
    Some((indent, nl))
}

/// 把一批记录插到结束标签所在行之前（沿用给定缩进/换行），只复制一次文本。
/// 批量替换用它合并插入缺失项，避免每个缺失 UID 各复制一遍全文。
fn insert_record_lines(
    text: &str,
    new_lines: &[&str],
    indent: &str,
    nl: &str,
) -> Option<String> {
    let anchor = text
        .rfind("</list>")
        .or_else(|| text.rfind("</records>"))?;
    let line_start = text[..anchor].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let extra: usize = new_lines
        .iter()
        .map(|line| indent.len() + line.len() + nl.len())
        .sum();
    let mut out = String::with_capacity(text.len() + extra);
    out.push_str(&text[..line_start]);
    for line in new_lines {
        out.push_str(indent);
        out.push_str(line);
        out.push_str(nl);
    }
    out.push_str(&text[line_start..]);
    Some(out)
}

/// 在映射表末尾追加一行记录（单条入口，single_replacement 用）。
fn append_record_line(text: &str, new_line: &str) -> Option<String> {
    let (indent, nl) = append_style(text)?;
    insert_record_lines(text, &[new_line], &indent, nl)
}

/// 写前备份：`<前缀>_YYYYMMDD-HHMMSS.xml`，同一目录内仅保留最近 `BACKUP_KEEP` 份。
/// 前缀用 ASCII 而非中文：FM 与各类脚本/同步盘处理非 ASCII 文件名更容易出岔子。
/// config.xml 用前缀 `config_backup`；档景快照用 `<快照词干>_backup`（见 commands::sync_group_snapshot）。
pub fn rotate_backup(src: &Path, dir: &Path, prefix: &str) -> Result<PathBuf, String> {
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    // 【同一秒内多次写档】时间戳只到秒，同秒第二次会撞上刚写的那份文件名，`fs::copy` 直接把它盖掉
    // ——备份反而丢了内容（还原替换的「压栈 + 下一步写档」就可能连着发生在同一秒）。
    // 撞名就加 `_02/_03…` 后缀：后缀接在时间戳后面，`…-231500_02` 仍排在 `…-231500` 之后，
    // 字典序=时间序不变。【为什么要补零】同秒超过 9 份时 `…_10` 的字典序会排到 `…_2` 前面，
    // 而轮转清理正是按排序砍最旧——那就会先删掉较新的那份（BACKUP_KEEP=10 让这个上限更近）。
    //
    // 【为什么扫目录取「最大序号 + 1」而不是试「候选名是否存在」】轮转会把最旧那份删掉，
    // 其中可能包括不带后缀的 `<前缀>_<秒>.xml`；只测 `exists()` 会在它被删后把同一个基础名
    // 再发一次，这份新备份的字典序排到最前，下一次清理立刻又把它当最旧砍掉（序号来回打转）。
    let stem_prefix = format!("{prefix}_{ts}");
    let mut max_seq = 0usize;
    let mut taken = false;
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.filter_map(|x| x.ok()) {
            let n = e.file_name().to_string_lossy().to_string();
            if !n.starts_with(&stem_prefix) || !n.ends_with(".xml") {
                continue;
            }
            taken = true;
            // 取时间戳之后那段（去掉 `.xml` 与分隔下划线）当序号；不带后缀的那份记 0。
            let tail = n[stem_prefix.len()..n.len() - ".xml".len()].trim_start_matches('_');
            max_seq = max_seq.max(tail.parse::<usize>().unwrap_or(0));
        }
    }
    let backup = if taken {
        // 序号至少从 2 起：`_01` 与被时间戳占掉的那个名字语义重复，只会让人误读。
        dir.join(format!("{stem_prefix}_{:02}.xml", (max_seq + 1).max(2)))
    } else {
        dir.join(format!("{stem_prefix}.xml"))
    };
    fs::copy(src, &backup).map_err(|e| e.to_string())?;
    // 【上层只看到「写前备份=是」】具体落在哪个文件、又清理了哪些旧备份，都只有这里知道；
    // 用户复查「上次替换前那份 config.xml」时全靠这条日志给出确切的文件名。
    log::info!(
        target: "xml",
        "已备份 {} → {}",
        src.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
        backup.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
    );
    // 列出目录下所有历史备份。
    let mut backups: Vec<_> = fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok())
        .filter(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.starts_with(prefix) && n.ends_with(".xml")
        })
        .map(|e| e.path())
        .collect();
    // 文件名含时间戳，字典序 = 时间序。
    backups.sort();
    // 超过 BACKUP_KEEP 份就删除最旧的（切片 [..len-KEEP] 是前面的旧备份）。
    if backups.len() > BACKUP_KEEP {
        // 被清理的是「第 n 份更早的备份」，用户发现某份历史备份不见了时，这条日志能解释是轮转删的
        // （而不是杀软/同步盘动的）。删除失败只 `let _ =` 吞掉（旧备份留着不影响正确性），故不逐份记名。
        let pruned = backups.len() - BACKUP_KEEP;
        for old in &backups[..backups.len() - BACKUP_KEEP] {
            let _ = fs::remove_file(old);
        }
        // 【份数只认常量】文案里的数字一律由 BACKUP_KEEP 展开，不能写成字面量：
        // 否则把常量调小/调大后日志会继续报旧数字，排查「备份怎么只剩 N 份」时被误导。
        log::info!(
            target: "xml",
            "备份已超过 {} 份，清理最旧的 {} 份（现有备份 {} 份）",
            BACKUP_KEEP,
            pruned,
            BACKUP_KEEP
        );
    }
    Ok(backup)
}

/// config.xml 的写前备份（前缀 `config_backup`，落在头像包目录内）。
/// `pub(crate)`：批次自动替换在「按快照归位 live」之前也要备份 live（那一步同样会覆盖它）。
pub(crate) fn backup_rotation(config_path: &Path, img_dir: &Path) -> Result<(), String> {
    rotate_backup(config_path, img_dir, "config_backup").map(|_| ())
}

/// 用 `src` 覆盖写档景快照 `snapshot_path`，覆盖前先把盘上的旧快照轮转备份到同目录。
/// 三处覆盖点走这里（切档备份、替换收尾同步、单人微调回写）；「还原替换」走
/// overwrite_snapshot_no_backup（同样覆盖，但不往撤销栈上再压一份）。
/// 【为什么档景也要备份】它是 Preserve/Overwrite 的判据源，也是「本档在这个包上此前有哪些映射」的
/// 唯一记录：config.xml 写坏了还有它能对照，而它自己被一次误替换、或一次被跳过的 restore 覆盖后，
/// 就没有第二份可回了——原有的备份只覆盖 live 文件。
/// 【为什么不做读取回退】备份只用于人工恢复，程序不去自动挑一份读：那等于把「猜哪份是对的」
/// 变成默认行为。恢复失败只留 WARNING，用户可在 .user/<存档>/ 里自己看到这些备份。
pub fn overwrite_snapshot(src: &Path, snapshot_path: &Path) -> Result<(), String> {
    overwrite_snapshot_inner(src, snapshot_path, true)
}

/// 覆盖档景快照但**不**轮转备份——「还原替换」回退链上第 2 步起用它（见 commands::restore_single_face）。
/// 【为什么只有第一步压栈】第一次点还原时先压一份「点还原之前」的状态（那是唯一不会自己留在备份里的
/// 状态）；之后每退一步都不该再压：回退过程产生的中间态不是新历史，压进链里会把「上一次写档之前」
/// 搅乱——下一次再按「更早一份」取就取不准，表现出来就是两个头像之间来回切。
pub fn overwrite_snapshot_no_backup(src: &Path, snapshot_path: &Path) -> Result<(), String> {
    overwrite_snapshot_inner(src, snapshot_path, false)
}

fn overwrite_snapshot_inner(src: &Path, snapshot_path: &Path, rotate: bool) -> Result<(), String> {
    if rotate && snapshot_path.is_file() {
        let dir = snapshot_path.parent().ok_or("快照路径没有父目录")?;
        let stem = snapshot_path
            .file_stem()
            .ok_or("快照文件名为空")?
            .to_string_lossy()
            .to_string();
        // 备份与快照同目录 → 删档时一起消失，不会散落到用户别的地方。
        rotate_backup(snapshot_path, dir, &format!("{stem}_backup"))?;
    }
    crate::json_store::copy_atomic(src, snapshot_path)
}

/// 从用户选中的图片绝对路径反推 (相对目录路径, 图名)。只认头像包内真实存在的图片：
/// 包根图片 → 目录为空串；子/孙目录图片 → 相对包根的目录路径，多级用 "/" 分隔（如 "MENA/sub"）。
/// 包外路径与不存在的文件一律返回 None——旧版对取不到相对路径的情况会退化成最后一级目录名，
/// 把包外图片也写进 config.xml，FM 读不到那张图还污染映射表，故按「单人微调只认包内图片」收紧。
/// 词干走 facepack_scanner::image_stem 唯一口径，与 scan_pack 的 root_images 同规则（"a.1.png" → "a.1"）。
pub fn parse_image_path_in_pack(img_dir: &str, image_path: &str) -> Option<(String, String)> {
    let p = Path::new(image_path);
    let ext = p.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(ext.as_str(), "png" | "jpg" | "jpeg") {
        return None;
    }
    let image = crate::facepack_scanner::image_stem(image_path)?;
    if image.starts_with('.') {
        return None;
    } // 拒收 ._x.png 等隐藏名，与池侧口径一致
    if !p.is_file() {
        return None;
    } // 手输路径可能打错：不存在的文件写进 config.xml 会替换「成功」但 FM 显示空
      // 两边 canonicalize 后做前缀剥离（Windows 大小写/分隔符不敏感的权威比较）；
      // 剥离失败 = 图片在包外（含不同盘），直接拒绝，不再退化取目录名。
    let parent = p.parent()?;
    let rel = parent
        .canonicalize()
        .ok()?
        .strip_prefix(&Path::new(img_dir).canonicalize().ok()?)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");
    Some((rel, image))
}

/// 探测实际图片文件（.png/.jpg/.jpeg）。
/// config.xml 里只存图片名不存扩展名，需按常见扩展名依次试找出真实文件。
/// ethnicity 为映射里的相对目录路径（"" = 包根，多级 "a/b" = 子/孙目录）。
pub fn resolve_image_file(img_dir: &Path, ethnicity: &str, image: &str) -> Option<String> {
    let mut base = img_dir.to_path_buf();
    if !ethnicity.is_empty() {
        for seg in ethnicity.split('/') {
            // 相对路径逐级拼接（"/" 统一分隔符）
            base = base.join(seg);
        }
    }
    for ext in ["png", "jpg", "jpeg"] {
        let p = base.join(format!("{image}.{ext}"));
        if p.is_file() {
            return Some(p.to_string_lossy().to_string());
        }
    }
    None // 三种扩展名都没找到
}

/// 「头像」列原文是否为裸词干（无路径分隔符、无扩展名）：只有裸词干才允许在头像包里递归兜底找同名图；
/// 带路径/带扩展名的输入已按其指定位置探测过，不再递归（避免歧义命中）。
pub fn is_bare_stem(avatar: &str) -> bool {
    !avatar.contains('/') && !avatar.contains('\\') && Path::new(avatar).extension().is_none()
}

/// 解析名单「头像」列原文为头像包内的实际图片文件（名单预览悬停/点击预览用）。
/// FM 导出时该列通常为空文本；非空时按用户可能填入的形态依次尝试：
///   1. 绝对路径（盘上确实存在的图片文件，原样返回）；
///   2. 相对头像包根的路径且自带扩展名（如 `African/face_1.png`），判存在即返回；
///   3. 不带扩展名的相对路径/裸词干（如 `face_kuka`、`MENA/sub/face_2`），
///      按 png/jpg/jpeg 依次探测（复用 resolve_image_file 的配置口径）。
/// 裸词干在包根子目录里的递归兜底由命令层借助头像扫描索引完成，本函数只做确定性路径探测。
pub fn resolve_avatar_path(img_dir: &Path, avatar: &str) -> Option<String> {
    let avatar = avatar.trim();
    if avatar.is_empty() {
        return None;
    }
    let raw = Path::new(avatar);
    // 1) 绝对路径：以文件真实存在为准。
    if raw.is_absolute() {
        return if raw.is_file() {
            Some(raw.to_string_lossy().to_string())
        } else {
            None
        };
    }
    let rel = img_dir.join(raw);
    // 2) 自带扩展名：相对包根判存在。
    if raw.extension().is_some() {
        return if rel.is_file() {
            Some(rel.to_string_lossy().to_string())
        } else {
            None
        };
    }
    // 3) 无扩展名：拆成「相对目录 + 词干」，按三种扩展名探测
    //    （裸词干的相对目录为空串 = 包根；多级用 "/" 分隔，与 resolve_image_file 同口径）。
    let rel_dir = raw
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let stem = raw.file_stem()?.to_string_lossy().to_string();
    if stem.is_empty() || stem == "." {
        return None;
    }
    resolve_image_file(img_dir, &rel_dir, &stem)
}

/// 给 UID 补随机人前缀的辅助（查询缓存时兼容两种形态）。
/// 同一球员 UID 在缓存里可能带 r- 也可能不带（随机人带、原生不带），返回两种形态都查一遍。
pub fn with_newgen_prefix_variants(uid: &str) -> [String; 2] {
    let prefixed = format!("{NEWGEN_UID_PREFIX}{uid}");
    [uid.to_string(), prefixed]
}

/// 快照预览的一行（对应前端 SnapshotEntry）：UID + 头像相对路径（from 原文，平铺包无目录前缀）
/// + 按当前展示组头像包解析出的实际图片路径（包内找不到为 None/null）。
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotEntry {
    pub uid: String,
    pub rel_path: String,
    pub image_path: Option<String>,
}

/// 快照预览取全量：把整份映射缓存摊平成预览行。imagePath 留空——文件探测按页做，
/// 前端对当前页调 query_snapshot_images 批量解析（整表几万条逐一探测开销太大）。
pub fn snapshot_entries(entries: &[MappingEntry]) -> Vec<SnapshotEntry> {
    entries
        .iter()
        .map(|e| SnapshotEntry {
            uid: e.uid.clone(),
            rel_path: record_from(&e.ethnicity, &e.image),
            image_path: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_mapping_reparses_identically_in_order() {
        // 【写读等价性依据】write_xml 按**传入顺序**逐行写出，parse_xml_entries 又按**文件顺序**
        // 返回，所以「拿本次 mapping 直填快照缓存」与「回读刚写出的文件」结果逐条相同（顺序也相同）。
        // 替换收尾省掉的正是那次回读（整表回读既慢又卡住按钮解禁）——
        // 这条断言就是那次省略的安全网：一旦 write/parse 的口径不再互逆，它会立刻失败。
        // data 覆盖平铺 / 种族目录 / 多级目录+点号词干三种形态。
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        let data = vec![
            MappingEntry {
                uid: "r-1001".into(),
                ethnicity: "".into(),
                image: "flat1".into(),
            },
            MappingEntry {
                uid: "r-1002".into(),
                ethnicity: "SpanMed".into(),
                image: "s.1".into(),
            },
            MappingEntry {
                uid: "2000000003".into(),
                ethnicity: "MENA/sub".into(),
                image: "deep".into(),
            },
        ];
        write_xml(&data, &pack, false).unwrap();
        let parsed = parse_xml_entries(&pack.join("config.xml")).unwrap();
        assert_eq!(parsed, data, "直填（用写入的 Vec）必须与回读文件逐条相同");
        // 字典版与有序版内容一致（同 UID 保留最后一条的语义不变）。
        let map = parse_xml(&pack.join("config.xml")).unwrap();
        assert_eq!(map.len(), 3);
        assert_eq!(map["2000000003"].image, "deep");
        // 产物的 FM 结构骨架也必须对：`<list id="maps">` 容器 + from 走「种族/词干」全路径。
        let text = std::fs::read_to_string(pack.join("config.xml")).unwrap();
        assert!(text.contains(r#"<list id="maps">"#));
        assert!(text.contains(r#"from="SpanMed/s.1""#));
    }

    #[test]
    fn parse_xml_entries_progress_reports_exact_total() {
        // 进度分母（RECORD_MARK 的字面计数）必须与真实解析出的条数一致。
        // 分母偏大只会让进度条在区间内提前停住（后面还有下一阶段的锚点，仍单调），不会越界；
        // 但若 RECORD_RE 改了而 RECORD_MARK 忘了同步，这条断言会立刻失败——两份口径的唯一守卫。
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        write_xml(
            &[
                MappingEntry {
                    uid: "2000000001".into(),
                    ethnicity: "Asian".into(),
                    image: "a1".into(),
                },
                MappingEntry {
                    uid: "r-2000000002".into(),
                    ethnicity: "MENA/sub".into(),
                    image: "m9".into(),
                },
                MappingEntry {
                    uid: "2000000003".into(),
                    ethnicity: "".into(),
                    image: "flat".into(),
                },
            ],
            &pack,
            false,
        )
        .unwrap();
        let mut seen: Vec<(usize, usize)> = Vec::new();
        let entries =
            parse_xml_entries_progress(&pack.join("config.xml"), &mut |d, t| seen.push((d, t)))
                .unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(
            seen.last().copied(),
            Some((3, 3)),
            "进度应报到 (条数, 条数)：{seen:?}"
        );
        // 模板自身（<record> 根元素、注释、<list>）不含行首标记，所以计数恰好等于映射行数。
        let text = std::fs::read_to_string(pack.join("config.xml")).unwrap();
        assert_eq!(text.matches(RECORD_MARK).count(), 3);
    }

    #[test]
    fn single_replacement_hits_only_target_line() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        write_xml(
            &[
                MappingEntry {
                    uid: "r-1001".into(),
                    ethnicity: "Asian".into(),
                    image: "a1".into(),
                },
                MappingEntry {
                    uid: "r-1002".into(),
                    ethnicity: "Asian".into(),
                    image: "a2".into(),
                },
            ],
            &pack,
            false,
        )
        .unwrap();
        assert!(single_replacement("r-1001", "MENA", "m9", &pack, false, false).unwrap());
        let parsed = parse_xml(&pack.join("config.xml")).unwrap();
        assert_eq!(parsed["r-1001"].ethnicity, "MENA");
        assert_eq!(parsed["r-1001"].image, "m9");
        assert_eq!(parsed["r-1002"].image, "a2"); // 未受影响
                                                  // 未命中：一个字节都不该动。旧实现照样重写整份文件，还白占一个备份轮转槽位。
        let cfg = pack.join("config.xml");
        let before = std::fs::read(&cfg).unwrap();
        let entries_before = std::fs::read_dir(&pack).unwrap().count();
        assert!(!single_replacement("r-9999", "MENA", "m9", &pack, true, false).unwrap());
        assert_eq!(
            std::fs::read(&cfg).unwrap(),
            before,
            "未命中却改写了 config.xml"
        );
        assert_eq!(
            std::fs::read_dir(&pack).unwrap().count(),
            entries_before,
            "未命中却打出了一份备份"
        );
    }


    #[test]
    fn single_replacement_inserts_missing_uid_only_when_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path();
        let cfg = pack.join("config.xml");
        std::fs::write(
            &cfg,
            "<record>\r\n    <list id=\"maps\">\r\n        <record from=\"Asian/a1\" to=\"graphics/pictures/person/1001/portrait\"/>\r\n    </list>\r\n</record>",
        )
        .unwrap();
        // 不允许新增：一个字节都不动。
        let before = std::fs::read(&cfg).unwrap();
        assert!(!single_replacement("2002", "SpanMed", "b2", pack, false, false).unwrap());
        assert_eq!(std::fs::read(&cfg).unwrap(), before);
        // 允许新增：插到 </list> 前，缩进沿用现有记录，CRLF 保持。
        assert!(single_replacement("2002", "SpanMed", "b2", pack, false, true).unwrap());
        let got = std::fs::read_to_string(&cfg).unwrap();
        assert!(
            got.contains("        <record from=\"SpanMed/b2\" to=\"graphics/pictures/person/2002/portrait\"/>"),
            "新增行缩进或内容不对: {got}"
        );
        assert_eq!(got.matches("\r\n").count(), 5, "CRLF 被改动: {got}");
        let parsed = parse_xml(&cfg).unwrap();
        assert_eq!(parsed["2002"].image, "b2");
        assert_eq!(parsed["1001"].image, "a1");
    }

    #[test]
    fn single_replacement_keeps_original_line_endings() {
        // FM 在 Windows 上写出的 config.xml 是 CRLF，且末行常没有换行符。
        // 用 lines() + join("\n") 的实现会把整份文件转成 LF——等于一次无谓的全文件改写。
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path();
        let cfg = pack.join("config.xml");
        std::fs::write(
            &cfg,
            "<records>\r\n\
             <record from=\"Asian/a1\" to=\"graphics/pictures/person/2000472008/portrait\"/>\r\n\
             <record from=\"Asian/a2\" to=\"graphics/pictures/person/2000472009/portrait\"/>\r\n\
             </records>",
        )
        .unwrap();
        assert!(single_replacement("2000472008", "SpanMed", "b1", pack, false, false).unwrap());
        let got = std::fs::read_to_string(&cfg).unwrap();
        assert_eq!(got.matches("\r\n").count(), 3, "CRLF 行尾被动过:\n{got}");
        assert!(
            !got.ends_with('\n'),
            "原本无尾换行，重写后不该冒出: {got:?}"
        );
        assert!(got.contains(r#"from="SpanMed/b1""#));
        assert!(
            got.contains(
                r#"<record from="Asian/a2" to="graphics/pictures/person/2000472009/portrait"/>"#
            ),
            "未命中的行被改动了"
        );
    }

    #[test]
    fn replace_many_lines_replaces_appends_and_backs_up_once() {
        // 批量语义：两条既有行被改写、一条新 uid 追加；未涉及的行逐字节不动；
        // 备份恰有一份且内容 = 批次前状态（对照逐条 single_replacement：N 份备份互相轮转挤掉批次前状态）。
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        write_xml(
            &[
                MappingEntry { uid: "r-1001".into(), ethnicity: "Asian".into(), image: "a1".into() },
                MappingEntry { uid: "r-1002".into(), ethnicity: "Asian".into(), image: "a2".into() },
            ],
            &pack,
            false,
        )
        .unwrap();
        let before = std::fs::read_to_string(pack.join("config.xml")).unwrap();
        let entries = vec![
            ("r-1001".to_string(), "MENA".to_string(), "m1".to_string()),
            ("r-1009".to_string(), "MENA".to_string(), "m9".to_string()), // 不在表里 → 追加
            ("r-1002".to_string(), "SpanMed".to_string(), "s2".to_string()),
        ];
        let results = replace_many_lines(&pack, &entries, true).unwrap();
        assert_eq!(results, vec![true, true, true]);
        let parsed = parse_xml(&pack.join("config.xml")).unwrap();
        assert_eq!(parsed["r-1001"].image, "m1");
        assert_eq!(parsed["r-1009"].image, "m9", "新 uid 应被追加");
        assert_eq!(parsed["r-1002"].image, "s2");
        // 恰一份备份，内容即批次前状态。
        let backups: Vec<_> = std::fs::read_dir(&pack)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("config_backup_"))
            .collect();
        assert_eq!(backups.len(), 1, "批量改写只该打一份备份");
        assert_eq!(std::fs::read_to_string(backups[0].path()).unwrap(), before);
    }

    #[test]
    fn replace_many_lines_last_mapping_wins_and_appends_each_uid_once() {
        // 与旧逐条实现同语义：同一 UID 多次出现按最后一次映射写；缺失 UID 只追加一行。
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        write_xml(
            &[MappingEntry {
                uid: "r-2000472001".into(),
                ethnicity: "Asian".into(),
                image: "old".into(),
            }],
            &pack,
            false,
        )
        .unwrap();
        let entries = vec![
            ("r-2000472001".to_string(), "P1".to_string(), "first".to_string()),
            ("r-2000479999".to_string(), "P2".to_string(), "new9".to_string()),
            ("r-2000472001".to_string(), "P3".to_string(), "last".to_string()),
            ("r-2000479999".to_string(), "P4".to_string(), "new9b".to_string()),
        ];
        let results = replace_many_lines(&pack, &entries, false).unwrap();
        assert_eq!(results, vec![true, true, true, true]);
        let parsed = parse_xml(&pack.join("config.xml")).unwrap();
        assert_eq!(parsed["r-2000472001"].ethnicity, "P3");
        assert_eq!(parsed["r-2000472001"].image, "last");
        assert_eq!(parsed["r-2000479999"].ethnicity, "P4");
        assert_eq!(parsed["r-2000479999"].image, "new9b");
        // 缺失 UID 只追加一行（重复 entries 不重复追加）。
        let text = std::fs::read_to_string(pack.join("config.xml")).unwrap();
        assert_eq!(
            text.matches(r#"to="graphics/pictures/person/r-2000479999/portrait""#).count(),
            1
        );
        assert_eq!(
            text.matches(r#"to="graphics/pictures/person/r-2000472001/portrait""#).count(),
            1
        );
    }

    #[test]
    fn replace_many_lines_rewrites_every_record_on_a_shared_line() {
        // 手工编辑过的文件可能把多条记录挤在一行：命中目标各改各的，同行无关记录原样保留；
        // 不能「一行只认第一条」——那会把第二条当缺失，在表尾追加出同一 UID 的重复行。
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        let shared = concat!(
            "<records>\n",
            r#"  <record from="old1" to="graphics/pictures/person/r-1001/portrait"/><record from="keep" to="graphics/pictures/person/r-7777/portrait"/>"#,
            "\n",
            r#"  <record from="old2" to="graphics/pictures/person/r-1002/portrait"/>"#,
            "\n",
            "</records>\n",
        );
        std::fs::write(pack.join("config.xml"), shared).unwrap();
        let entries = vec![
            ("r-1001".to_string(), "MENA".to_string(), "m1".to_string()),
            ("r-1002".to_string(), "MENA".to_string(), "m2".to_string()),
        ];
        let results = replace_many_lines(&pack, &entries, false).unwrap();
        assert_eq!(results, vec![true, true]);
        let text = std::fs::read_to_string(pack.join("config.xml")).unwrap();
        assert!(text.contains(r#"from="MENA/m1""#), "同行第一条没改：{text}");
        assert!(text.contains(r#"from="MENA/m2""#), "第二条（独立行）没改：{text}");
        assert!(text.contains(r#"from="keep""#), "同行无关记录必须原样保留：{text}");
        assert!(!text.contains("old1") && !text.contains("old2"), "旧映射残留：{text}");
        assert_eq!(
            text.matches(r#"person/r-1001/portrait"#).count(),
            1,
            "同一 UID 不得出现两行（表尾追加了重复记录）：{text}"
        );
        assert_eq!(text.matches(r#"person/r-1002/portrait"#).count(), 1);
        assert_eq!(text.lines().count(), 4, "不该插入新行：{text}");
    }

    #[test]
    fn replace_many_lines_without_config_reports_all_missed() {
        // 包里没有 config.xml：逐条报未命中，不创建任何文件。
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        let entries = vec![("r-1".to_string(), "A".to_string(), "a.png".to_string())];
        let results = replace_many_lines(&pack, &entries, true).unwrap();
        assert_eq!(results, vec![false]);
        assert!(!pack.join("config.xml").exists());
        assert_eq!(std::fs::read_dir(&pack).unwrap().count(), 0, "不该打出备份");
    }

    #[test]
    fn overwrite_snapshot_backs_up_the_previous_one() {
        // 档景是 Preserve/Overwrite 的判据源，也是「本档此前有哪些映射」的唯一记录：
        // 覆盖它之前必须先把盘上那份备份下来（live config.xml 与档景都要有轮转备份）。
        let dir = tempfile::tempdir().unwrap();
        let snap = dir.path().join("graphics_a_snapshot-1234abcd.xml");
        fs::write(&snap, "旧档景").unwrap();
        let live = dir.path().join("config.xml");
        fs::write(&live, "新档景").unwrap();

        overwrite_snapshot(&live, &snap).unwrap();

        assert_eq!(fs::read_to_string(&snap).unwrap(), "新档景");
        let backups = backups_in(dir.path(), "graphics_a_snapshot-1234abcd_backup_");
        assert_eq!(backups.len(), 1, "覆盖旧档景前应留下一份备份：{backups:?}");
        assert_eq!(fs::read_to_string(&backups[0]).unwrap(), "旧档景");
    }

    /// 还原用的覆盖：不轮转备份。否则下一次还原会把刚还原出来的状态当成「写档之前」，连点即来回切。
    #[test]
    fn overwrite_snapshot_no_backup_keeps_the_undo_stack() {
        let dir = tempfile::tempdir().unwrap();
        let snap = dir.path().join("graphics_a_snapshot-1234abcd.xml");
        fs::write(&snap, "替换前").unwrap();
        let live = dir.path().join("config.xml");
        fs::write(&live, "替换后").unwrap();

        overwrite_snapshot(&live, &snap).unwrap(); // 普通写档：把「替换前」压进撤销栈
        assert_eq!(backups_in(dir.path(), "graphics_a_snapshot-1234abcd_backup_").len(), 1);

        fs::write(&live, "替换前").unwrap();
        overwrite_snapshot_no_backup(&live, &snap).unwrap(); // 还原：只覆盖，不压栈
        assert_eq!(fs::read_to_string(&snap).unwrap(), "替换前");
        let backups = backups_in(dir.path(), "graphics_a_snapshot-1234abcd_backup_");
        assert_eq!(backups.len(), 1, "还原不得再轮转一份备份：{backups:?}");
    }

    /// 同一秒内的第二次写档不能覆盖上一份备份（撞名加后缀，且后缀仍按时间序排）。
    #[test]
    fn rotate_backup_twice_in_one_second_keeps_both() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("config.xml");
        fs::write(&src, "第一份").unwrap();
        let b1 = rotate_backup(&src, dir.path(), "config_backup").unwrap();
        fs::write(&src, "第二份").unwrap();
        let b2 = rotate_backup(&src, dir.path(), "config_backup").unwrap();

        assert_ne!(b1, b2, "两次备份必须是两份不同的文件");
        assert_eq!(fs::read_to_string(&b1).unwrap(), "第一份");
        assert_eq!(fs::read_to_string(&b2).unwrap(), "第二份");
        // 备份链按文件名排序 = 时间序：后写的那份必须排在后面
        let mut names: Vec<PathBuf> = backups_in(dir.path(), "config_backup");
        names.sort();
        assert_eq!(names, vec![b1, b2]);
    }

    /// 轮转上限：超过 BACKUP_KEEP 份只留最新那些；同秒连写超过 9 次时顺序也不能乱
    /// （后缀必须补零，否则 `_10` 排到 `_2` 前面，清理会先砍掉较新的那份）。
    #[test]
    fn rotate_backup_prunes_to_keep_and_keeps_time_order() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("config.xml");
        // 多写 3 份：既要验证「多的被砍」，也要让同秒内超过 9 次（覆盖补零边界）
        let total = BACKUP_KEEP + 3;
        let mut written: Vec<PathBuf> = Vec::new();
        for i in 0..total {
            fs::write(&src, format!("第 {i} 份")).unwrap();
            written.push(rotate_backup(&src, dir.path(), "config_backup").unwrap());
        }

        let left = backups_in(dir.path(), "config_backup"); // 已按文件名升序
        assert_eq!(left.len(), BACKUP_KEEP, "只该留最近 {BACKUP_KEEP} 份：{left:?}");
        // 留下来的必须恰是最新那几份，且排序 = 写入顺序（跨秒/同秒两种情形都成立）
        assert_eq!(left, written[written.len() - BACKUP_KEEP..].to_vec());
        // 被砍的是最旧的几份，它们的文件名不该再出现
        for old in &written[..written.len() - BACKUP_KEEP] {
            assert!(!left.contains(old), "最旧的 {old:?} 应已被轮转清理");
        }
    }

    /// 目录内以 `prefix` 开头、以 .xml 结尾的文件（备份清单）。
    fn backups_in(dir: &Path, prefix: &str) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                let n = p.file_name().unwrap().to_string_lossy().to_string();
                n.starts_with(prefix) && n.ends_with(".xml")
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn atomic_write_leaves_no_temp_file_in_the_pack() {
        // config.xml 走 tmp+rename 落盘，临时文件必须与它同目录（同卷才能原子替换）。
        // 写完一点不剩：残留在头像包里的 *.tmp-* 用户会当成垃圾，而实现一旦退化（改用 fs::write
        // 或忘了清理）只有读目录才能发现，所以这条断言直接盯目录内容。
        let dir = tempfile::tempdir().unwrap();
        let entries = [MappingEntry {
            uid: "r-2000472008".into(), // 位数要符合 RECORD_RE 的 \d{4,}，否则回读恒为 0 条
            ethnicity: "Asian".into(),
            image: "x".into(),
        }];
        write_xml(&entries, dir.path(), false).unwrap();
        write_xml(&entries, dir.path(), false).unwrap(); // 覆写已存在的目标同样不留残骸
        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "写后残留临时文件：{leftovers:?}");
        assert_eq!(parse_xml(&dir.path().join("config.xml")).unwrap().len(), 1);
    }

    #[test]
    fn record_from_flat_and_nested() {
        assert_eq!(record_from("", "img1"), "img1");
        assert_eq!(record_from("MENA", "m9"), "MENA/m9");
    }

    #[test]
    fn flat_roundtrip_and_single_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        // 平铺条目：write 出 from="img1"（无目录前缀），parse 回 ("", "img1")
        write_xml(
            &[MappingEntry {
                uid: "r-1001".into(),
                ethnicity: "".into(),
                image: "img1".into(),
            }],
            &pack,
            false,
        )
        .unwrap();
        let text = std::fs::read_to_string(pack.join("config.xml")).unwrap();
        assert!(text.contains(r#"from="img1""#));
        let parsed = parse_xml(&pack.join("config.xml")).unwrap();
        assert_eq!(parsed["r-1001"].ethnicity, "");
        assert_eq!(parsed["r-1001"].image, "img1");
        // 单人替换 pack="" → from="image"（平铺形态）
        assert!(single_replacement("r-1001", "", "img2", &pack, false, false).unwrap());
        let parsed2 = parse_xml(&pack.join("config.xml")).unwrap();
        assert_eq!(
            (
                parsed2["r-1001"].ethnicity.as_str(),
                parsed2["r-1001"].image.as_str()
            ),
            ("", "img2")
        );
    }

    #[test]
    fn parse_image_path_in_pack_and_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let root_s = dir.path().to_string_lossy().to_string();
        let eth = dir.path().join("MENA");
        std::fs::create_dir_all(&eth).unwrap();
        std::fs::write(eth.join("m9.png"), b"png").unwrap();
        // 嵌套：取父目录名为种族（对等旧 parse_image_path 行为）
        assert_eq!(
            parse_image_path_in_pack(&root_s, &eth.join("m9.png").to_string_lossy()),
            Some(("MENA".into(), "m9".into()))
        );
        // 孙目录：相对路径多级（"/" 分隔），resolve 同口径命中
        let deep = dir.path().join("MENA").join("sub");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("d2.png"), b"png").unwrap();
        assert_eq!(
            parse_image_path_in_pack(&root_s, &deep.join("d2.png").to_string_lossy()),
            Some(("MENA/sub".into(), "d2".into()))
        );
        assert_eq!(
            resolve_image_file(dir.path(), "MENA/sub", "d2"),
            Some(deep.join("d2.png").to_string_lossy().to_string())
        );
        // 平铺：父 == 根 → 种族为空串
        std::fs::write(dir.path().join("r1.png"), b"png").unwrap();
        assert_eq!(
            parse_image_path_in_pack(&root_s, &dir.path().join("r1.png").to_string_lossy()),
            Some(("".into(), "r1".into()))
        );
        // 点号文件名：file_stem 规则（与 scan_pack 的 root_images 一致）
        std::fs::write(dir.path().join("a.1.png"), b"png").unwrap();
        assert_eq!(
            parse_image_path_in_pack(&root_s, &dir.path().join("a.1.png").to_string_lossy()),
            Some(("".into(), "a.1".into()))
        );
        // 非图片扩展名 → None；隐藏名 → None；裸相对文件名（无父目录）→ None
        assert_eq!(
            parse_image_path_in_pack(&root_s, &dir.path().join("x.txt").to_string_lossy()),
            None
        );
        assert_eq!(
            parse_image_path_in_pack(&root_s, &dir.path().join("._h.png").to_string_lossy()),
            None
        );
        assert_eq!(parse_image_path_in_pack(&root_s, "r9.png"), None);
        // resolve：嵌套命中种族目录；空 ethnicity 命中包根；找不到 → None
        assert_eq!(
            resolve_image_file(dir.path(), "MENA", "m9"),
            Some(eth.join("m9.png").to_string_lossy().to_string())
        );
        assert_eq!(
            resolve_image_file(dir.path(), "", "r1"),
            Some(dir.path().join("r1.png").to_string_lossy().to_string())
        );
        assert_eq!(resolve_image_file(dir.path(), "MENA", "nope"), None);
    }

    #[test]
    fn parse_image_path_in_pack_rejects_outside_and_missing() {
        let dir = tempfile::tempdir().unwrap();
        let root_s = dir.path().to_string_lossy().to_string();
        // 包根合法图作对照（能反推出空目录）
        std::fs::write(dir.path().join("in.png"), b"png").unwrap();
        assert_eq!(
            parse_image_path_in_pack(&root_s, &dir.path().join("in.png").to_string_lossy()),
            Some(("".into(), "in".into()))
        );
        // 包外同盘目录（tempdir 的兄弟目录）：旧版会退化取最后一级目录名放行，现在必须拒
        let out = dir.path().parent().unwrap().join("ngm_out_of_pack");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("o1.png"), b"png").unwrap();
        assert_eq!(
            parse_image_path_in_pack(&root_s, &out.join("o1.png").to_string_lossy()),
            None
        );
        // 路径在包内但文件不存在（手输打错字）
        assert_eq!(
            parse_image_path_in_pack(&root_s, &dir.path().join("ghost.png").to_string_lossy()),
            None
        );
    }

    #[test]
    fn resolve_avatar_path_variants() {
        let dir = tempfile::tempdir().unwrap();
        // 包根图（裸词干，无扩展名 → png/jpg/jpeg 探测）。
        std::fs::write(dir.path().join("face_kuka.png"), b"png").unwrap();
        assert_eq!(
            resolve_avatar_path(dir.path(), "face_kuka"),
            Some(
                dir.path()
                    .join("face_kuka.png")
                    .to_string_lossy()
                    .to_string()
            )
        );
        // 自带扩展名的相对路径。
        assert_eq!(
            resolve_avatar_path(dir.path(), "face_kuka.png"),
            Some(
                dir.path()
                    .join("face_kuka.png")
                    .to_string_lossy()
                    .to_string()
            )
        );
        // 子目录词干（多级相对路径，补扩展名）。
        let sub = dir.path().join("MENA").join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("face_2.jpg"), b"jpg").unwrap();
        assert_eq!(
            resolve_avatar_path(dir.path(), "MENA/sub/face_2"),
            Some(sub.join("face_2.jpg").to_string_lossy().to_string())
        );
        // 反斜杠分隔同样成立（Windows 用户手写路径；Linux 下反斜杠不是路径分隔符，故仅 Windows 断言）。
        #[cfg(windows)]
        assert_eq!(
            resolve_avatar_path(dir.path(), r"MENA\sub\face_2"),
            Some(sub.join("face_2.jpg").to_string_lossy().to_string())
        );
        // 绝对路径：存在才命中。
        let abs = dir.path().join("abs_face.png");
        std::fs::write(&abs, b"png").unwrap();
        assert_eq!(
            resolve_avatar_path(dir.path(), &abs.to_string_lossy()),
            Some(abs.to_string_lossy().to_string())
        );
        // 空白 / 不存在的词干 / 不存在的绝对路径 → None（子目录递归查找不在本函数职责内）。
        assert_eq!(resolve_avatar_path(dir.path(), "   "), None);
        assert_eq!(resolve_avatar_path(dir.path(), "no_such_face"), None);
        assert_eq!(
            resolve_avatar_path(
                dir.path(),
                &dir.path().join("missing.png").to_string_lossy()
            ),
            None
        );
    }

    #[test]
    fn snapshot_entries_flatten_and_resolve_by_page() {
        // 全量摊平：rel_path 复原 from 原文，imagePath 留空（探测按页走 resolve_avatar_path）。
        let entries = vec![
            MappingEntry {
                uid: "r-1001".into(),
                ethnicity: "SpanMed".into(),
                image: "img1".into(),
            },
            MappingEntry {
                uid: "2000472008".into(),
                ethnicity: String::new(),
                image: "ghost".into(),
            },
        ];
        let all = snapshot_entries(&entries);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].rel_path, "SpanMed/img1");
        assert_eq!(all[0].image_path, None);
        assert_eq!(all[1].rel_path, "ghost"); // 平铺条目无目录前缀

        // 按页解析：rel_path 经 resolve_avatar_path 找得到图 → 绝对路径；找不到 → None。
        let tmp = tempfile::tempdir().unwrap();
        let eth = tmp.path().join("SpanMed");
        std::fs::create_dir_all(&eth).unwrap();
        std::fs::write(eth.join("img1.png"), b"png").unwrap();
        let resolved = resolve_avatar_path(tmp.path(), &all[0].rel_path)
            .unwrap_or_else(|| panic!("img1 应能解析"));
        assert!(resolved.ends_with("img1.png"));
        assert_eq!(resolve_avatar_path(tmp.path(), &all[1].rel_path), None);
    }
}
