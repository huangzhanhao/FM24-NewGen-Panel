//! Tauri 命令层：前端 invoke 的全部入口。
//!
//! 【设计】数据留在 Rust，IPC 只传摘要/分页，状态变更后回传 AppSnapshot 整体刷新。
//! 命令与后台替换线程并发，故共享字段用 Mutex/Arc、运行与取消标志用 AtomicBool。
//! 返回 Result<T, String> 的 Err 文案由前端直接弹窗展示。
//!
//! 【分块】按业务域排列，跨域共用设施在最前、单元测试在最后，块前标记一一对应：
//!   ① 公共设施（状态 / 缓存 / 进度上报）→ ② 存档与组 → ③ 完整性校验与扫描
//!   → ④ 批量替换 → ⑤ 单人换脸与名单预览 → ⑥ 快照与工作区文件
//!   → ⑦ AI 文生图（实现在 image_ai）→ ⑧ 单元测试。
//! 返回前端的结构体跟随各自域，一律 #[serde(rename_all = "camelCase")]，字段须与前端 types.ts 一致。
//!
//! 【登记】命令需带 #[tauri::command] 并在 lib.rs 的 invoke_handler 里登记，缺一即「命令未找到」。
//! 命令函数名必须全 crate 唯一：宏按函数名导出包装器，重名会直接编译失败。
use crate::face_mapper::{FaceMapper, Mode};
use crate::facepack_scanner::{self, IntegrityResult, PackScan, PackSig, GENERATED_DIR};
use crate::image_ai::{self, gen_queue, Config};
use crate::json_store;
use crate::logger::{LogPage, LogSink, Logger};
use crate::nationality::{self, NationalityDoc};
use crate::profile_manager::ProfileManager;
use crate::replace_flow::{self, Outcome, ReplaceParams};
use crate::rtf_scanner::{PlayerRecord, RosterCounts, RosterSummary, RtfScanner};
use crate::templates::{self, RuleConfig};
use crate::xml_parser::{self, MappingEntry, SnapshotEntry};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tauri::{AppHandle, Emitter, Manager, State};

// 标准二的 14 目录常量保留在此 re-export（validate_image_dirs 与既有测试引用路径不变）；
// 标准三目录清单已由 rule_config 的 standard3.json（FolderList）取代，不再有硬编码常量。
pub use crate::facepack_scanner::FACEPACK_DIRS;

// ===================== ① 公共设施（状态 / 缓存 / 进度上报，跨域共用） ================================================

/// 应用全局状态（lib.rs 的 setup 里 app.manage 交给 Tauri 托管）。
/// 命令与后台替换线程并发，故共享数据用 Mutex、跨线程引用用 Arc、标志用 AtomicBool。
pub struct AppState {
    pub pm: Mutex<ProfileManager>, // 存档管理器（Mutex 保证同一时刻只有一个线程操作）
    pub logger: Arc<Logger>,       // 日志门面（Arc 跨线程共享；写入走 log 门面，回查走内存缓冲）
    pub cancel: Arc<AtomicBool>,   // 请求取消标志
    pub running: Arc<AtomicBool>,  // 是否正在替换
    pub rtf_cache: Arc<Mutex<Arc<Vec<PlayerRecord>>>>, // 最近一次解析的球员缓存（Arc 句柄：流水线只克隆指针，不整表复制；作用域见 clear_caches_if_scope_changed）
    /// 名单缓存代次：每次整份替换（清空/扫描填充/panic 作废）+1。分块协议把它随块回传，
    /// 前端据此发现「同条数重填」这类 total 不变的换代（见 query_players_chunk）。
    pub roster_gen: Arc<AtomicU64>,
    pub roster_meta: Arc<Mutex<Option<RosterSummary>>>, // 最近一次扫描的名单摘要伴随态（与 rtf_cache 同生共死；None=本会话未扫描）
    pub roster_origin: Arc<Mutex<Option<RosterOrigin>>>, // 名单缓存的来源（kind + 扫描当时的路径；与 rtf_cache 同生共死，替换前据此判断能否复用）
    pub mapping_cache: Arc<Mutex<Vec<MappingEntry>>>, // 最近一次生成的映射缓存（同上；两者切档/切组/换名单一律清空）
    pub faces_cache: Arc<Mutex<Option<FaceIndex>>>, // 「扫描头像」的包索引缓存（替换可复用）
    pub snapshot_cache: Arc<Mutex<Option<SnapshotCache>>>, // 快照解析缓存（快照预览分页复用；「读取快照」与替换收尾都会写）
    pub image: Arc<Mutex<Config>>,                         // 生图生效配置（image_ai.json + 默认双来源）
    pub image_keys: Arc<Mutex<HashMap<String, String>>>,   // 会话内的明文 Key（密文随配置行落盘，本表只缓存解密结果）
    pub queue: Arc<Mutex<gen_queue::QueueState>>,               // 批量生成队列（条目列表 + cancel 标志）
    /// 「还原替换」的回退链游标（会话级，键 = 档 / 头像包目录 / UID；见 restore_single_face）
    pub(crate) restore_cursor: Arc<Mutex<HashMap<RestoreKey, RestoreCursor>>>,
    pub data_dir: PathBuf,                                 // 应用数据目录（标准规则 data/rules/ 在其下）
}

/// 「扫描头像」产出的索引缓存：目录 + 完整扫描结果 + 目录签名。
/// 【命中条件】`img_dir` 相同**且**签名一致（见 facepack_scanner::PackSig）。
/// 映射（FM 显示空白头像）且全无提示；签名把这一情况拦在复用之前。切组（img_dir 变）仍然直接失效。
pub struct FaceIndex {
    pub img_dir: String,
    pub scan: Arc<PackScan>,
    pub sig: Option<PackSig>,
}

/// 「读取快照」产出的解析缓存：快照文件路径 + 有序映射条目（快照预览分页查询复用）。
/// 查询时按路径比对，路径不符即失效（切档/切组后由「读取快照」重新填充）。
/// 两个写入点：「读取快照」命令；替换成功收尾的自动同步（sync_group_snapshot）。
pub struct SnapshotCache {
    pub xml_path: String,
    pub entries: Vec<MappingEntry>,
}

// 跟着「当前档 / 当前组」走的内存缓存：作用域变更即作废

/// 「缓存作用域」：决定 `rtf_cache` / `mapping_cache` 归谁用的三个量——当前档、当前组、当前组的名单路径。
/// 【为什么需要它】这两个缓存是「最近一次解析/生成的」语义，**没有路径键**
/// （不像 `snapshot_cache` 按快照路径命中、`faces_cache` 按目录 + 目录签名），它们的归属完全由这三项决定。
fn cache_scope(pm: &ProfileManager) -> (String, Option<String>, String) {
    (pm.cur_prf.clone(), pm.cur_group.clone(), pm.get_cur_rtf())
}

/// 存档/组/名单变更后调用：作用域变了就清掉名单缓存与名单摘要伴随态（宁缺勿旧）。
/// 清空后前端据快照把 `rosterReady` 复位，各预览回到引导空态，等下一次「扫描RTF」或替换重新填充。
fn clear_caches_if_scope_changed(state: &State<'_, AppState>, before: (String, Option<String>, String)) {
    // 锁只在这一句里持有：先取出改后的作用域，随后的三把锁与 pm 无嵌套关系。
    let after = cache_scope(&state.pm.lock().unwrap());
    if after == before {
        return; // 作用域没变（例如删的是别的组）：手上这份缓存仍然对应当前档当前组
    }
    // 换代与换内容必须在同一把锁内完成：分块读取在缓存锁里读代次，锁外读到的配对才不自相矛盾。
    {
        let mut cache = state.rtf_cache.lock().unwrap();
        *cache = Arc::new(Vec::new());
        state.roster_gen.fetch_add(1, Ordering::SeqCst);
    }
    state.mapping_cache.lock().unwrap().clear();
    *state.roster_meta.lock().unwrap() = None;
    *state.roster_origin.lock().unwrap() = None;
}

/// 轻量任务（检查完整性 / 扫描头像 / 扫描RTF / 读取快照）的进度载荷：
/// 除任务名与百分比外还带「第 current 个 / 共 total 个」，状态栏据此显示原始计数。
/// 不复用 ProgressPayload：替换流水线只报阶段与百分比，两者形状与消费方不同。
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TaskProgressPayload {
    pub status: String,
    pub value: u8,
    pub current: usize,
    pub total: usize,
}

/// 「轻量任务」进度事件名（前端 stores 里 listen("task:progress")）。
const TASK_PROGRESS_EVENT: &str = "task:progress";

/// 轻量任务的进度上报器：把「第 n 个 / 共 total 个」折算成百分比 emit 给前端状态栏。
/// 【为何按百分比去重】几个扫描都是逐项上报（大名单可达数万行），每次都 emit 会刷爆 IPC——
/// 只在百分比真的变了才发，最多 101 条事件。
struct TaskProgress {
    app: AppHandle,
    status: &'static str,
    current: usize,   // 最近一次上报的「已完成个数」
    total: usize,     // 最近一次上报的「总个数」
    last: Option<u8>, // 上一次发出的百分比（None = 还没发过）
}

impl TaskProgress {
    /// 新建上报器；status 是状态栏上显示的任务名（如「扫描RTF」）。
    fn new(app: &AppHandle, status: &'static str) -> Self {
        Self {
            app: app.clone(),
            status,
            current: 0,
            total: 0,
            last: None,
        }
    }

    /// 上报「已完成第 current 个 / 共 total 个」（total == 0 视为无事可做 → 直接 100%）。
    fn report(&mut self, current: usize, total: usize) {
        self.current = current;
        self.total = total;
        let value = if total == 0 {
            100
        } else {
            ((current * 100) / total).min(100) as u8
        };
        self.emit(value);
    }

    /// 开始上报 0%：点击后立刻在状态栏显示任务名，避免长解析期间看起来毫无响应。
    fn begin(&mut self) {
        self.emit(0);
    }

    /// 收尾上报 100%：命令成功返回前必须调一次，否则总数为 0 或任务过快时进度条会停在半路。
    fn finish(&mut self) {
        self.emit(100);
    }

    fn emit(&mut self, value: u8) {
        if self.last == Some(value) {
            return;
        }
        self.last = Some(value);
        let _ = self.app.emit(
            TASK_PROGRESS_EVENT,
            TaskProgressPayload {
                status: self.status.into(),
                value,
                current: self.current,
                total: self.total,
            },
        );
    }
}

// ===================== ② 存档与组 ====================================================================================

/// 一个头像包（组）的摘要：目录 + 已设 RTF 与 FM 存档路径。
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct GroupInfo {
    pub img_dir: String,
    pub rtf: String,
    pub fm: String,
}

/// 一份 config.xml 的路径与存在性（快照附带，前端渲染 config.xml 行）。
/// 存档台有两份：头像包内的 live config.xml，以及本档本组的存档快照（.user 下的副本）。
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ConfigXmlInfo {
    pub path: String,
    pub exists: bool,
}

/// 应用全局快照：一次性把前端需要的所有状态打包返回（前端拿到后整体替换本地状态）。
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AppSnapshot {
    pub profiles: Vec<String>,             // 所有存档名
    pub current_profile: String,           // 当前激活存档
    pub groups: Vec<GroupInfo>,            // 当前存档下的所有组
    pub current_group: Option<String>,     // 当前选中组（Option 对应前端 null）
    pub current_rtf: String,               // 当前组的 RTF
    pub current_fm: String,                // 当前组的 FM 存档
    pub replacing: bool,                   // 是否正在替换
    pub config_xml: Option<ConfigXmlInfo>, // 本档本组的存档快照（config.xml 的存档副本；无选中组为 None）
    pub pack_config_xml: Option<ConfigXmlInfo>, // 当前头像包内的 live config.xml（FM 实际读取的映射文件）
    pub log_path: String,                  // 日志文件路径
    /// 球员/职员缓存条数：就绪胶囊判断「缓存合法且非空」的唯一口径（0 = 未就绪）。
    pub roster_count: usize,
    /// 缓存来源：None = 本会话未扫描；"rtf" | "fm" | "memory"。
    pub roster_kind: Option<&'static str>,
}

/// 把 ProfileManager 的当前状态汇总成一个 AppSnapshot（发给前端的快照）。
/// 【复用】几乎每个命令改完状态后都会调它，把最新状态回传前端，前端据此刷新界面。
fn snapshot(state: &State<'_, AppState>) -> AppSnapshot {
    // 先取缓存口径再碰 pm：扫描命令会先锁 pm 再写缓存，这里反向加锁即可与它错开（不持 pm 等缓存）。
    let roster_count = state.rtf_cache.lock().unwrap().len();
    let roster_kind = state.roster_origin.lock().unwrap().as_ref().map(|o| o.kind);
    let pm = state.pm.lock().unwrap(); // 加锁读取存档管理器（lock 期间独占）
                                       // 当前组的存档 XML 快照路径（.user/<存档名>/<目录末段>.xml，存档资料里的那份）。
                                       // 切组/替换后随快照自动刷新；从未替换过的组无快照（exists=false）。
    let config_xml = match pm.cur_group.as_ref() {
        Some(g) => {
            let path = crate::paths::group_xml_path(&pm.user_cfg_path(), &pm.cur_prf, g);
            Some(ConfigXmlInfo {
                path: path.to_string_lossy().to_string(),
                exists: path.is_file(),
            })
        }
        None => None,
    };
    // 头像包根目录下的 live config.xml：FM 实际读取的映射文件（与上面 .user 里的存档快照区分）。
    let pack_config_xml = pm.cur_group.as_ref().map(|g| {
        let path = Path::new(g).join("config.xml");
        ConfigXmlInfo {
            path: path.to_string_lossy().to_string(),
            exists: path.is_file(),
        }
    });
    AppSnapshot {
        profiles: pm.config.profile.keys().cloned().collect(),
        current_profile: pm.cur_prf.clone(),
        groups: pm
            .prf_cfg
            .groups
            .iter()
            .map(|(dir, g)| GroupInfo {
                img_dir: dir.clone(),
                rtf: g.rtf.clone(),
                fm: g.fm.clone(),
            })
            .collect(),
        current_group: pm.cur_group.clone(),
        current_rtf: pm.get_cur_rtf(),
        current_fm: pm.get_cur_fm(),
        replacing: state.running.load(Ordering::SeqCst), // SeqCst 是最严格的内存顺序（跨线程同步标志）
        config_xml,
        pack_config_xml,
        log_path: state.logger.path().to_string_lossy().to_string(),
        roster_count,
        roster_kind,
    }
}

/// 获取应用全局快照（前端启动时、或需要强制刷新时调）。
#[tauri::command]
pub fn get_app_state(state: State<'_, AppState>) -> AppSnapshot {
    snapshot(&state)
}

/// 新建并激活存档。name 会先 trim 去首尾空白。
#[tauri::command]
pub fn create_profile(state: State<'_, AppState>, name: String) -> Result<AppSnapshot, String> {
    let name = name.trim().to_string();
    // 新建即激活会触发快照交换（写 config.xml）：与批量替换/自动替换共用同一把写锁。
    let Some(guard) = RunningGuard::acquire(&state.running) else {
        return Err(BUSY_WRITING.into());
    };
    let mut pm = state.pm.lock().unwrap();
    let before = cache_scope(&pm); // 新建即激活＝切档：改前记作用域，改完比对作废名单/映射缓存
    pm.create_profile(&name)?;
    drop(pm);
    drop(guard); // 先解锁再取快照：否则返回的 replacing 会谎报「正在替换」
    clear_caches_if_scope_changed(&state, before);
    state.logger.info("profile", format!("创建并激活 Profile: {name}"));
    Ok(snapshot(&state))
}

/// 删除存档。'No Profile' 不可删（返回错误提示）。
#[tauri::command]
pub fn delete_profile(state: State<'_, AppState>, name: String) -> Result<AppSnapshot, String> {
    // 删除当前激活档会切回 No Profile（快照交换、写 config.xml）；删别的档会删其快照目录。
    let Some(guard) = RunningGuard::acquire(&state.running) else {
        return Err(BUSY_WRITING.into());
    };
    let mut pm = state.pm.lock().unwrap();
    let before = cache_scope(&pm); // 删的是当前激活档时会连带切回 No Profile → 作用域变化
    let was_current = pm.cur_prf == name; // 删的是当前激活档时，delete_profile 会自动切回 No Profile
    if !pm.delete_profile(&name)? {
        return Err("无法删除缺省档 No Profile".into());
    }
    drop(pm); // 显式释放锁（因为后面 snapshot() 会再次加锁，不先释放会死锁）
    drop(guard); // 文件改动已结束；先解锁再取快照，避免误报 replacing
    clear_caches_if_scope_changed(&state, before);
    let suffix = if was_current {
        "（当前激活档，已切回 No Profile）"
    } else {
        ""
    };
    state.logger.info("profile", format!("删除 Profile: {name}{suffix}"));
    Ok(snapshot(&state))
}

/// 切换存档（含快照存取：保存旧档各组 config.xml、恢复新档各组快照）。
#[tauri::command]
pub fn switch_profile(state: State<'_, AppState>, name: String) -> Result<AppSnapshot, String> {
    // 切档＝保存旧档 config.xml + 恢复新档快照到 live，必须与自动替换/单人保存互斥。
    let Some(guard) = RunningGuard::acquire(&state.running) else {
        return Err(BUSY_WRITING.into());
    };
    let mut pm = state.pm.lock().unwrap();
    let before = cache_scope(&pm); // 切档＝换了一套名单/映射：改前记下作用域，改完作废缓存
    pm.load_profile(&name)?;
    // 切档后把全局配置 profiles.json 也落盘（记住新的激活位）。
    crate::json_store::save(&pm.user_cfg_path().join("profiles.json"), &pm.config)?;
    drop(pm);
    drop(guard); // 快照交换已结束；先解锁再取快照，避免误报 replacing
    clear_caches_if_scope_changed(&state, before);
    state.logger.info("profile", format!("激活 Profile: {name}"));
    Ok(snapshot(&state))
}

/// 关联头像包目录（新目录自动建组并设为当前组）。未激活存档时不允许。
#[tauri::command]
pub fn select_image_directory(state: State<'_, AppState>, path: String) -> Result<AppSnapshot, String> {
    // 关联头像包会新建/切换当前组：与自动替换的档/组作用域互斥。
    let Some(guard) = RunningGuard::acquire(&state.running) else {
        return Err(BUSY_WRITING.into());
    };
    let mut pm = state.pm.lock().unwrap();
    if pm.cur_prf == "No Profile" {
        return Err("请先创建并激活一个 Profile".into());
    }
    let before = cache_scope(&pm); // 当前组会变（新组）
    pm.ensure_group(&path).ok_or("目录不可用")?;
    drop(pm);
    drop(guard); // 组切换已结束；先解锁再取快照，避免误报 replacing
    clear_caches_if_scope_changed(&state, before);
    Ok(snapshot(&state))
}

/// 设置当前组的 RTF 名单路径。
#[tauri::command]
pub fn set_current_rtf(state: State<'_, AppState>, path: String) -> Result<AppSnapshot, String> {
    let mut pm = state.pm.lock().unwrap();
    let before = cache_scope(&pm); // 名单路径属作用域：换名单后旧解析结果不再对应当前组
    if !pm.set_cur_rtf(&path)? {
        return Err("请先选择头像包目录（当前无组）".into());
    }
    drop(pm);
    clear_caches_if_scope_changed(&state, before);
    Ok(snapshot(&state))
}

/// .fm 命令层错误三要素：与 fm_parser 内部同一文案契约，命令层只用于扩展名守卫等前置失败。
/// 版本判定尚未发生（还没进解析），版本槽固定写「未知（版本判定未完成）」。
fn fm_guard_err(path: &Path, detail: &str) -> String {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    format!("FM 存档失败：文件「{name}」｜版本：未知（版本判定未完成）｜阶段：前置校验｜{detail}")
}

/// 设置当前组的 FM 存档路径。扩展名守卫只拒绝非 .fm，不参与任何来源分派（名单来源由扫描命令决定）。
/// cache_scope 三元不含 fm：比对必相等 → 不清缓存（换 .fm 路径不作废已扫描的名单，状态点由前端标注来源）。
#[tauri::command]
pub fn set_current_fm(state: State<'_, AppState>, path: String) -> Result<AppSnapshot, String> {
    let p = Path::new(&path);
    let is_fm = matches!(p.extension().and_then(|e| e.to_str()), Some(e) if e.eq_ignore_ascii_case("fm"));
    if !is_fm {
        return Err(fm_guard_err(p, "不是 .fm 存档"));
    }
    let mut pm = state.pm.lock().unwrap();
    let before = cache_scope(&pm);
    if !pm.set_cur_fm(&path)? {
        return Err("请先选择头像包目录（当前无组）".into());
    }
    drop(pm);
    clear_caches_if_scope_changed(&state, before); // 三元不含 fm → 必相等，实际不清
    Ok(snapshot(&state))
}

/// 切换当前头像包（组）。
#[tauri::command]
pub fn set_current_group(state: State<'_, AppState>, img_dir: String) -> Result<AppSnapshot, String> {
    // 切组会改变后续命令的写档作用域；写盘期间拒绝切换，避免与自动替换的固化作用域错位。
    let Some(guard) = RunningGuard::acquire(&state.running) else {
        return Err(BUSY_WRITING.into());
    };
    let mut pm = state.pm.lock().unwrap();
    let before = cache_scope(&pm); // 换组：名单/映射缓存都属上一个组
    if !pm.set_cur_group(&img_dir)? {
        return Err("组不存在".into());
    }
    drop(pm);
    drop(guard); // 组切换已结束；先解锁再取快照，避免误报 replacing
    clear_caches_if_scope_changed(&state, before);
    Ok(snapshot(&state))
}

/// 删除组（同时删掉其快照）。
/// `expect_group` = 用户确认删除时界面上的当前组：写锁内比对，防止确认后切组导致删错目标。
#[tauri::command]
pub fn delete_group(
    state: State<'_, AppState>,
    img_dir: String,
    expect_group: Option<String>,
) -> Result<AppSnapshot, String> {
    // 删组会删快照目录：与正在写 config.xml/快照的替换互斥。
    let Some(guard) = RunningGuard::acquire(&state.running) else {
        return Err(BUSY_WRITING.into());
    };
    ensure_write_scope(&state, None, expect_group.as_deref())?;
    let mut pm = state.pm.lock().unwrap();
    let before = cache_scope(&pm); // 删当前组会使当前组回退到剩下的组 → 作用域变化
    if !pm.delete_group(&img_dir)? {
        return Err("组不存在".into());
    }
    drop(pm);
    drop(guard); // 删组已结束；先解锁再取快照，避免误报 replacing
    clear_caches_if_scope_changed(&state, before);
    Ok(snapshot(&state))
}

/// 预览指定存档（仅供前端下拉浏览，不改变后端当前档/激活状态）；currentProfile 返回被浏览的存档名，激活仍需调 switch_profile。
#[tauri::command]
pub fn preview_profile(state: State<'_, AppState>, name: String) -> Result<AppSnapshot, String> {
    let pm = state.pm.lock().unwrap();
    let (prf_cfg, cur_group) = pm.preview_cfg(&name)?;
    // 浏览档的快照路径与存在性（与激活档口径一致）。
    let config_xml = cur_group.as_ref().map(|g| {
        let path = crate::paths::group_xml_path(&pm.user_cfg_path(), &name, g);
        ConfigXmlInfo {
            path: path.to_string_lossy().to_string(),
            exists: path.is_file(),
        }
    });
    // 头像包内的 live config.xml（按被浏览档的组路径计算，与激活档口径一致）。
    let pack_config_xml = cur_group.as_ref().map(|g| {
        let path = Path::new(g).join("config.xml");
        ConfigXmlInfo {
            path: path.to_string_lossy().to_string(),
            exists: path.is_file(),
        }
    });
    Ok(AppSnapshot {
        profiles: pm.config.profile.keys().cloned().collect(),
        current_profile: name, // 浏览口径：返回被浏览的存档名
        groups: prf_cfg
            .groups
            .iter()
            .map(|(dir, g)| GroupInfo {
                img_dir: dir.clone(),
                rtf: g.rtf.clone(),
                fm: g.fm.clone(),
            })
            .collect(),
        current_group: cur_group.clone(),
        current_rtf: cur_group.as_ref().and_then(|g| prf_cfg.groups.get(g)).map(|g| g.rtf.clone()).unwrap_or_default(),
        current_fm: cur_group.as_ref().and_then(|g| prf_cfg.groups.get(g)).map(|g| g.fm.clone()).unwrap_or_default(),
        replacing: state.running.load(Ordering::SeqCst),
        config_xml,
        pack_config_xml,
        log_path: state.logger.path().to_string_lossy().to_string(),
        roster_count: state.rtf_cache.lock().unwrap().len(),
        roster_kind: state.roster_origin.lock().unwrap().as_ref().map(|o| o.kind),
    })
}

// ===================== ③ 完整性校验与扫描 ============================================================================

// 「检查完整性」结果 IntegrityResult 已下沉到 facepack_scanner（属头像包分类判定的领域产物）。

/// 「扫描头像」返回摘要：图片总数 + 命中的标准号（0=无法识别）。
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ImageScanResult {
    pub total: usize,
    pub standard: u8,
}

// 「扫描RTF」返回摘要复用 rtf_scanner::RosterSummary（与替换路径同一口径），命令层不再另建类型。

/// 校验头像包目录，返回缺失的种族子目录名（按标准二的 14 目录对照）。不访问全局状态，无需 State。
/// 前端已无调用点（完整性检查统一走 `check_integrity`），保留给测试与内部复用。
#[allow(dead_code)] // 已从 invoke_handler 摘除，仅保留函数供测试/内部复用
#[tauri::command]
pub fn validate_image_dirs(img_dir: String) -> Vec<String> {
    // 目录下已有的子目录名收集成集合，再对照标准 14 个目录筛出缺失项。
    let existing: std::collections::HashSet<String> = std::fs::read_dir(&img_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    FACEPACK_DIRS.iter().filter(|d| !existing.contains(**d)).map(|d| d.to_string()).collect()
}

/// 「检查完整性」：按规则配置的目录口径（FolderList / 码域）识别头像包归属哪个标准，返回可补全的缺失目录与多余目录。
/// 判定逻辑在 facepack_scanner::check_integrity_progress。命令层只负责加载规则配置、把结果回传前端（IPC），并把核对进度发给状态栏。
/// 采用 async 是因为平铺包顶层条目可达数万，同步执行会把界面重绘与进度事件一起堵住。
#[tauri::command]
pub async fn check_integrity(
    app: AppHandle,
    state: State<'_, AppState>,
    img_dir: String,
) -> Result<IntegrityResult, String> {
    let config = RuleConfig::load(&state.data_dir)?;
    // 进度以「头像包顶层条目」为单位（先列目录拿到分母再逐条核对），状态栏显示 n/total。
    let mut progress = TaskProgress::new(&app, "检查完整性");
    let result = facepack_scanner::check_integrity_progress(&img_dir, &config.dir_specs(), &mut |done, total| {
        progress.report(done, total)
    });
    state.logger.info(
        "scan",
        format!(
            "检查完整性完成：{}（缺失 {} 个、多余 {} 个目录）",
            layout_label(result.standard, &config),
            result.missing.len(),
            result.extra.len()
        ),
    );
    progress.finish();
    Ok(result)
}

/// 批量创建缺失目录（前端确认后调用）。
#[tauri::command]
pub fn create_missing_dirs(img_dir: String, names: Vec<String>) -> Result<(), String> {
    let count = names.len();
    for name in names {
        std::fs::create_dir_all(Path::new(&img_dir).join(&name)).map_err(|e| format!("创建目录 {name} 失败: {e}"))?;
    }
    log::info!(target: "scan", "已创建缺失目录 {count} 个");
    Ok(())
}

/// 标准号的中文标注（写日志用）。目录数取该标准口径的要求目录数，不在这里硬编码。
/// 标准四按反向校验只要求一级骨架（11 个种族码目录），日志里同样报这个骨架数量。
fn layout_label(standard: u8, config: &RuleConfig) -> String {
    let dirs = |n: u8| {
        config
            .dir_specs()
            .into_iter()
            .find(|(t, _)| *t == n)
            .map(|(_, s)| s.required().len())
            .unwrap_or(0)
    };
    match standard {
        1 => "标准一/图片直铺".to_string(),
        2 => format!("标准二/{} 目录", dirs(2)),
        3 => format!("标准三/{} 目录", dirs(3)),
        4 => format!("标准四/{} 目录（四码分层）", dirs(4)),
        _ => "无法识别".to_string(),
    }
}

/// 「扫描RTF」核心：格式识别 + 全量解析名单（全字段入库），返回 (摘要, 记录列表, 行数账目)。
/// 识别失败 → Err("RTF 格式不合法：…")，文案带首个不合法字段定位，前端弹窗直接展示。
/// 第三个返回值（保留/过滤/跳过/非数据行）只给调用方的 INFO 摘要用：本工具的职责是
/// 「N 个人 → N 张脸」，行消失了必须在日志里看得见，否则用户以为名单本来就只有这么短。
fn scan_rtf_core(
    rtf_path: &str,
    nat: Arc<nationality::NationalityTable>,
    logger: &impl LogSink,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<(RosterSummary, Vec<PlayerRecord>, RosterCounts), String> {
    // 用调用方刚读盘的那份表构造扫描器：本轮解析与「国籍对照表当前版本」严格一致。
    let mut scanner = RtfScanner::with_nationality(nat);
    scanner.detect_format(Path::new(rtf_path), logger)?;
    // filter=false：展示全量名单（替换流程才按「仅随机人」过滤）；按钮无取消入口，故传恒 false 的标志。
    let (data, counts) =
        scanner.parse_roster_progress(Path::new(rtf_path), false, logger, &AtomicBool::new(false), progress)?;
    // 摘要口径统一收在 RosterSummary（随机人前缀判定、拓展信息判定都不在这里重复一遍）。
    Ok((RosterSummary::from_records(&scanner, &data), data, counts))
}

/// 「扫描头像」：扫描当前组头像包并缓存索引（供替换复用），结果写日志。采用 async 避免阻塞界面。
#[tauri::command]
pub async fn scan_images(app: AppHandle, state: State<'_, AppState>) -> Result<ImageScanResult, String> {
    let img_dir = { state.pm.lock().unwrap().cur_group.clone().ok_or("请先选择头像包目录")? };
    let config = RuleConfig::load(&state.data_dir)?;

    // 进度以「一级子目录」为单位（见 scan_pack_progress），扫完一个大包能明显看到进度在走。
    let mut progress = TaskProgress::new(&app, "扫描头像");
    let t = Instant::now(); // 扫盘是替换流水线的最大单项开销，单独记一条供对比
    let (total, standard, scan) =
        facepack_scanner::scan_and_total_progress(&img_dir, &config.dir_specs(), &mut |done, total| {
            progress.report(done, total)
        })?;
    let scan_elapsed = t.elapsed();
    // 目录签名随索引一起存：替换复用前先比对，包内文件被增删时重扫，避免拿过期索引写错映射。
    // 计时与扫盘分开记：pack_sig 要逐个一级目录数一遍（标准三 28 万图约 0.2 s，与扫盘同量级）。
    let t_sig = Instant::now();
    let sig = facepack_scanner::pack_sig(&img_dir);
    let sig_elapsed = t_sig.elapsed();
    // Arc 包一层入缓存：复用时只涨引用计数，不复制整份索引。
    *state.faces_cache.lock().unwrap() = Some(FaceIndex {
        img_dir,
        scan: Arc::new(scan),
        sig,
    });
    state.logger.info(
        "scan",
        format!(
            "扫描头像完成：{total} 张图片（{}），扫盘耗时 {:.1?}，目录签名 {:.1?}",
            layout_label(standard, &config),
            scan_elapsed,
            sig_elapsed
        ),
    );
    progress.finish();
    Ok(ImageScanResult { total, standard })
}

/// 「扫描RTF」：解析当前组 RTF 并填充名单预览缓存，结果写日志。采用 async 避免阻塞界面。
#[tauri::command]
pub async fn scan_rtf(app: AppHandle, state: State<'_, AppState>) -> Result<RosterSummary, String> {
    let rtf = { state.pm.lock().unwrap().get_cur_rtf() };
    if rtf.is_empty() {
        return Err("请先选择 RTF 名单".into());
    }
    // 扫描前重读国籍对照表：手改 data/nationalities.json 后无需重启；文件改坏时直接报错，
    // 不拿上一次的表静默解析出一份缺行的名单。
    let nat = nationality::refresh(&state.data_dir)?;
    // 进度以「数据行」为单位（解析前先数一遍行数拿到分母，见 parse_roster_progress）。
    let mut progress = TaskProgress::new(&app, "扫描RTF");
    let t = Instant::now(); // 解析耗时（识别 + 全量解析），与替换流水线同一段同口径
    let (summary, data, counts) = scan_rtf_core(&rtf, nat, &*state.logger, &mut |done, total| progress.report(done, total))?;
    {
        let mut cache = state.rtf_cache.lock().unwrap();
        *cache = Arc::new(data);
        state.roster_gen.fetch_add(1, Ordering::SeqCst);
    } // 名单预览（query_players）直接读这份缓存（全字段）
    *state.roster_meta.lock().unwrap() = Some(summary.clone()); // 摘要伴随态：与缓存同生共死（读取侧格式三件套的来源）
    // 来源记录同样随缓存在此落位：替换前按它判断能否复用（缓存没有路径键，只能靠这份记录判归属）。
    *state.roster_origin.lock().unwrap() = Some(RosterOrigin { kind: "rtf", path: rtf.clone() });
    state.logger.info(
        "scan",
        format!(
            "扫描 RTF 完成：{} 条（随机人 {}，{}，{}）{}，耗时 {:.1?}",
            summary.total,
            summary.newgen,
            summary.format,
            summary.language,
            counts.log_tail(),
            t.elapsed()
        ),
    );
    progress.finish();
    Ok(summary)
}

/// 「运行游戏读取」：扫描正在运行的 FM24 进程内存并填充同一份名单缓存。
/// 与 scan_fm 同口径：成功才写缓存，失败保留旧缓存（三要素 Err 直接透传给前端）。
#[tauri::command]
pub async fn scan_fm_memory(app: AppHandle, state: State<'_, AppState>) -> Result<RosterSummary, String> {
    // 与两条文件扫描一致：扫描前重读国籍对照表，改坏直接报错，不拿旧表静默解析出缺行的名单。
    let nat = nationality::refresh(&state.data_dir)?;
    let logger = state.logger.clone();
    let mut progress = TaskProgress::new(&app, "运行游戏读取");
    progress.begin();
    logger.info("mem", "开始读取游戏进程内存");
    let t = Instant::now();
    let scan = tauri::async_runtime::spawn_blocking(move || {
        let cancel = AtomicBool::new(false);
        let result = crate::fm_memory::scan_running_game(&nat, &*logger, &cancel, &mut |done, total| {
            progress.report(done, total)
        });
        if result.is_ok() {
            progress.finish();
        }
        result
    })
    .await
    .map_err(|e| format!("游戏内存读取的后台线程异常退出：{e}"))??;
    {
        let mut cache = state.rtf_cache.lock().unwrap();
        *cache = Arc::new(scan.records);
        state.roster_gen.fetch_add(1, Ordering::SeqCst);
    }
    *state.roster_meta.lock().unwrap() = Some(scan.summary.clone());
    // 来源标记：路径对内存路线没有意义（同一份游戏数据），留空串。
    *state.roster_origin.lock().unwrap() = Some(RosterOrigin { kind: "memory", path: String::new() });
    state.logger.info(
        "mem",
        format!(
            "游戏内存读取完成：{} 条（随机人 {}），耗时 {:.1?}",
            scan.summary.total,
            scan.summary.newgen,
            t.elapsed()
        ),
    );
    Ok(scan.summary)
}

/// 静默探活头像包：只判定标准与目录完整性，不写日志、不发进度（就绪胶囊按组变更调用）。
/// 判定逻辑与 check_integrity 同源，只是没有状态栏与日志副作用。
#[tauri::command]
pub fn probe_pack(state: State<'_, AppState>, img_dir: String) -> Result<IntegrityResult, String> {
    let config = RuleConfig::load(&state.data_dir)?;
    Ok(facepack_scanner::check_integrity_progress(&img_dir, &config.dir_specs(), &mut |_, _| {}))
}


/// 「扫描FM存档」：解析当前组 .fm 存档（全量混合名单）并填充名单缓存，结果写日志。
/// CPU 密集且耗时在几十秒级：解析放 spawn_blocking 后台线程，避免占住 async 运行时；
/// 解析器按阶段上报 20/30/55/80/100，并逐阶段写 INFO 日志（前端日志抽屉可实时看到进展）。
/// 失败在写缓存之前返回：三要素 Err 由 parse_fm_save 产出（完整上下文 Error 日志也在其内部），不返回部分结果。
#[tauri::command]
pub async fn scan_fm(app: AppHandle, state: State<'_, AppState>) -> Result<RosterSummary, String> {
    let fm = { state.pm.lock().unwrap().get_cur_fm() };
    if fm.is_empty() {
        return Err("请先选择 FM 存档".into());
    }
    if !matches!(Path::new(&fm).extension().and_then(|e| e.to_str()), Some(e) if e.eq_ignore_ascii_case("fm")) {
        return Err(fm_guard_err(Path::new(&fm), "不是 .fm 存档"));
    }
    // 与 scan_rtf 同款：扫描前重读国籍对照表，改坏直接报错，不拿旧表静默解析出缺行的名单。
    let nat = nationality::refresh(&state.data_dir)?;
    let logger = state.logger.clone();
    let mut progress = TaskProgress::new(&app, "扫描FM存档");
    // 先落 0% 与一条开始日志：解压 game_db 的几十秒里至少看得到任务名与阶段日志。
    progress.begin();
    logger.info("scan", format!("开始扫描 FM 存档：{fm}"));
    let t = Instant::now();
    let fm_path = Path::new(&fm).to_path_buf();
    let parsed = tauri::async_runtime::spawn_blocking(move || {
        let result = crate::fm_parser::parse_fm_save(
            &fm_path,
            &nat,
            false,
            &*logger,
            &AtomicBool::new(false),
            &mut |done, total| progress.report(done, total),
        );
        if result.is_ok() {
            progress.finish();
        }
        result
    })
    .await
    .map_err(|e| format!("扫描 FM 存档的后台线程异常退出：{e}"))?;
    let (data, summary, counts) = parsed?;
    {
        let mut cache = state.rtf_cache.lock().unwrap();
        *cache = Arc::new(data);
        state.roster_gen.fetch_add(1, Ordering::SeqCst);
    }
    *state.roster_meta.lock().unwrap() = Some(summary.clone()); // 与 scan_rtf 同款：摘要随缓存一并落位
    *state.roster_origin.lock().unwrap() = Some(RosterOrigin { kind: "fm", path: fm.clone() });
    state.logger.info(
        "scan",
        format!(
            "扫描 FM 存档完成：{} 条（随机人 {}，{}，{}）{}，耗时 {:.1?}",
            summary.total,
            summary.newgen,
            summary.format,
            summary.language,
            counts.log_tail(),
            t.elapsed()
        ),
    );
    Ok(summary)
}

// ===================== ④ 批量替换 ====================================================================================

/// 替换进度载荷（replace:progress 事件）。current/total 是阶段内计数，无可数单位时为 0/0（前端只显示百分比）。
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ProgressPayload {
    pub status: String,
    pub value: u8,
    pub current: usize,
    pub total: usize,
}

/// 前端发起替换时传来的参数（Deserialize = 从前端 JSON 解析而来）。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceArgs {
    pub mode: String,
    pub filter_newgen: bool,
    pub allow_duplicates: bool,
    pub save_backup: bool,
    /// 用户已在发起前的预检（`preflight_replace`）里确认过「本次可能把本档既有映射清空」。
    /// 前端只在预检要求确认、且用户点了确认时才置 true——它不能由界面勾选，否则等于没有守卫。
    pub allow_blank: bool,
}

/// 「发起前预检」的返回体（对应前端 preflight_replace）。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightResult {
    /// 是否需要用户确认后才发起。判定只有一条：本次有可能把本档既有映射写成空表。
    pub needs_confirm: bool,
    /// 本档本组档景里现有的映射条数（确认后最坏情况会被整体覆盖掉的条数）。
    pub existing: usize,
}

/// `replace` 通道的事件去重器：只在「阶段文案 或 百分比」变化时放行。
/// 【为何键里不能带 current/total】替换流水线的阶段内部现在按项上报（逐球员抽图可达数万次），
/// 计数每项都在变——把计数放进键等于没去重，照样刷爆 IPC。
/// 百分比本就是由 current/total 折算来的，放行时把当时的计数一并带出去，两者自洽。
struct ProgressDedup {
    last: Option<(String, u8)>,
}

impl ProgressDedup {
    /// 返回 true 表示这次该 emit（并把本次的 (阶段文案, 百分比) 记为上次）。
    fn should_emit(&mut self, status: &str, value: u8) -> bool {
        if self.last.as_ref().is_some_and(|(s, v)| s == status && *v == value) {
            return false;
        }
        self.last = Some((status.to_string(), value));
        true
    }
}

/// 「正在写 config.xml / 存档快照」的全局互斥失败文案。
/// 批量替换、批次自动替换、单人保存/微调/重掷、切档切组都写同一份 live config.xml 与快照，
/// 任何一方在写期间其他方都必须被明确拒绝，不能靠 UI 护栏（护栏在队列 finished 后已解除）。
const BUSY_WRITING: &str = "正在写入 config.xml（替换或自动替换进行中），请等它完成后再操作";

/// 「正在替换/写入」标志的 RAII 守卫：Drop 时复位，让「校验提前 return」「线程正常收尾」「线程 panic」 三条路径共用同一出口。
/// 只靠 store(false) 不行：复位点与线程末尾相隔很远，中间任何一次 panic 都会跳过复位：running 永久为 true，导致界面全局禁用且无法再发起替换。
///
/// 【acquire 是统一的写锁入口】所有会改 config.xml/快照的命令都必须先 `acquire` 并持有到写完：
/// 只有「检查再写」会留下检查与写之间的窗口，自动替换的批次写盘正好落在这种窗口里。
struct RunningGuard(Arc<AtomicBool>);

impl RunningGuard {
    /// 原子地占用标志；已被占用返回 None（调用方据此明确拒绝/跳过，不得继续写）。
    fn acquire(flag: &Arc<AtomicBool>) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| RunningGuard(Arc::clone(flag)))
    }

    /// 主动复位。**三处补发 `replace:finished` 的调用方（正常收尾、线程 panic、自动扫描失败）
    /// 都必须先调它、再 emit。**
    /// 【为什么不能只靠 Drop】Drop 要等线程闭包结束，而它前面那句 `app.emit` 是把事件投递给主线程
    /// 再等主线程接手；主线程那一刻若正忙在别的事情上（例如 tauri-plugin-dialog 那个原生弹窗的嵌套
    /// 消息循环），这次 emit 就会把本线程按在原地震不动——running 跟着一起被按住，界面持续全局禁用。
    /// 复位挪到 emit 之前，emit 卡多久都不再影响解锁。
    /// store(false) 幂等，Drop 再走一遍无害，于是 panic、参数校验失败这些没走到 release 的路径仍然由 Drop 兜住。
    fn release(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// 后台替换线程的入参：收成结构体是为了让线程体能被 catch_unwind 包住，而 panic 后还需句柄发补救事件。
struct ReplaceCtx {
    app: AppHandle,
    logger: Arc<Logger>,
    cancel: Arc<AtomicBool>,
    /// 唯一的 running 复位出口：线程函数返回（正常或 unwind）时 Drop。
    _running: RunningGuard,
    rtf_cache: Arc<Mutex<Arc<Vec<PlayerRecord>>>>,
    /// 名单缓存代次（与 rtf_cache 同源）：panic 作废缓存时同步 +1，分块读取据此丢弃旧代块。
    roster_gen: Arc<AtomicU64>,
    mapping_cache: Arc<Mutex<Vec<MappingEntry>>>,
    faces_cache: Arc<Mutex<Option<FaceIndex>>>,
    snapshot_cache: Arc<Mutex<Option<SnapshotCache>>>,
    snapshot_path: Option<PathBuf>,
    /// 名单摘要伴随态：与 rtf_cache 同生共死；缓存非空而摘要缺失时走兜底（见 fallback_roster_meta）。
    roster_meta: Arc<Mutex<Option<RosterSummary>>>,
    /// 名单缓存必须由扫描命令（运行游戏读取 / 扫描.fm存档 / 扫描RTF）预先填充，替换不再自扫描。
    params: ReplaceParams,
}

/// 名单摘要缺失（缓存非空但 roster_meta 为 None 的异常态）时的兜底：六字段全构造，
/// 不硬编码计数字段、不中断流程。取用方必须先记 WARN「兜底摘要」。
fn fallback_roster_meta(roster: &[PlayerRecord]) -> RosterSummary {
    RosterSummary {
        total: roster.len(),
        newgen: roster.iter().filter(|r| r.uid.starts_with(crate::rtf_scanner::NEWGEN_UID_PREFIX)).count(),
        detailed: roster.iter().any(|r| r.detailed.is_some()),
        format: "FM 存档名单",
        format_code: crate::rtf_scanner::RtfFormat::ExtPlayer,
        language: "English".to_string(),
    }
}

/// 名单数据的来源（只记录、不再触发扫描）：kind 区分 rtf/fm/memory。
/// 命中缓存时沿用扫描时记下的那份，替换收尾不覆盖。
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RosterOrigin {
    pub kind: &'static str, // "rtf" | "fm" | "memory"
    pub path: String,
}



/// 缓存被 panic 毒化时才作废（未中毒的保留原样）。
/// 先判中毒：`replace_flow::run` 不持锁，多数 panic 不会毒化谁，顺手清缓存会把已载入的名单一起丢掉。
/// 必须 clear_poison：中毒会永久粘在 Mutex 上，之后每次 lock().unwrap() 都 panic ，等于界面解禁了但任何命令一调就炸。
fn wipe_if_poisoned<T: Default>(cell: &Mutex<T>) -> bool {
    if !cell.is_poisoned() {
        return false;
    }
    *cell.lock().unwrap_or_else(|e| e.into_inner()) = T::default();
    cell.clear_poison();
    true
}

impl ReplaceCtx {
    /// 线程正常路径：取球员/职员缓存 → 比对目录签名决定复用还是现扫 → 跑流水线 → 收尾写缓存/同步快照 → 发完成事件。
    fn body(&mut self) {
        // 【缓存是唯一输入】替换不再自扫描 RTF/.fm：缓存为空即失败，提示用户先到存档资料台
        // 运行游戏读取或扫描 .fm 存档。命令主体无法回传 Err（线程已启动），只能经
        // replace:finished(failed) + Error 日志转达；不调 run()、不写 config.xml。
        let roster = {
            let cache = self.rtf_cache.lock().unwrap();
            Arc::clone(&*cache)
        };
        if roster.is_empty() {
            let msg = "球员/职员缓存为空，请先在「存档资料」运行游戏读取或扫描 .fm 存档".to_string();
            self.logger.error("replace", msg);
            // 先复位再 emit：emit 可能被主线程序列按住，而界面解锁只认这次 finished 事件（与收尾同口径）。
            self._running.release();
            let _ = self.app.emit(
                "replace:finished",
                serde_json::json!({ "result": "failed", "roster": null }),
            );
            return;
        }
        let meta = self.roster_meta.lock().unwrap().clone().unwrap_or_else(|| {
            // 缓存非空而摘要缺失：兜底摘要保证流水线有格式口径可带，不中断流程。
            self.logger.warn("replace", "名单摘要缺失，使用兜底摘要");
            fallback_roster_meta(&roster)
        });
        self.params.roster = roster;
        self.params.roster_meta = meta;
        // 签名比对挪进线程：pack_sig 要逐个一级目录数一遍（标准三的 28 万图约 0.2 s），
        // 留在同步命令里会让点击「替换」后先有一段无响应（约 0.2 s）。
        let t_sig = Instant::now();
        let want_sig = facepack_scanner::pack_sig(&self.params.img_dir);
        let reuse = self
            .faces_cache
            .lock()
            .unwrap()
            .as_ref()
            .filter(|c| c.img_dir == self.params.img_dir)
            .filter(|c| c.sig.is_some() && c.sig == want_sig)
            .map(|c| c.scan.clone());
        self.logger.info(
            "replace",
            format!(
                "头像包索引缓存：{}，目录签名比对耗时 {:.1?}",
                if reuse.is_some() {
                    "命中（复用，不扫盘）"
                } else {
                    "未命中（将现场扫盘）"
                },
                t_sig.elapsed()
            ),
        );
        self.params.pre_scan = reuse;
        // 跑流水线；progress 回调里通过 emit 把进度发给前端（事件名 replace:progress）。
        // 流水线关键步骤的日志经 logger 记录，由 log:batch 事件实时回显前端日志面板。
        // 阶段内部按项上报（逐球员抽图可达数万次），去重后才 emit——见 ProgressDedup。
        let emit_app = self.app.clone();
        let mut dedup = ProgressDedup { last: None };
        let result = replace_flow::run(
            &self.params,
            &mut |status: &str, value: u8, current: usize, total: usize| {
                if !dedup.should_emit(status, value) {
                    return;
                }
                let _ = emit_app.emit(
                    "replace:progress",
                    ProgressPayload {
                        status: status.into(),
                        value,
                        current,
                        total,
                    },
                );
            },
            &self.cancel,
            &*self.logger,
        );
        // 【收尾计时】下面这段（把两份缓存写回去 + 同步存档快照 + 发完成事件）全在 run() 返回之后，
        // 不属于流水线自己的「总耗时」，却卡着 running 复位（界面全局禁用）——必须单独计时才看得见。
        let t_tail = Instant::now();
        // 只写映射缓存；名单缓存由扫描命令（scan_rtf / scan_fm / 线程内自动扫描）填充，替换不覆盖：
        // 带回来的名单是 filter_newgen 过滤后的子集，无条件写回会不可逆丢行（二次放开过滤也恢复不了全量）。
        // mapping 留一份给快照直填。
        let mapping = result.mapping;
        let mapping_empty = mapping.is_empty();
        // 【失败/取消 不写映射缓存】带回来的是空表，无条件写回会清掉上一轮映射，
        // 而作用域根本没变（用户还得重扫并丢掉筛选、排序与页码）。
        if matches!(result.outcome, Outcome::Finished) {
            *self.mapping_cache.lock().unwrap() = mapping.clone();
        }
        // 【索引回填】本轮现场扫盘的话，把索引连同目录签名写回缓存，下次同目录只付签名比对成本，省掉整包重扫。
        // 签名复用线程开头那份 want_sig：替换只写 config.xml 与 config_backup_*.xml，两者都不入签名，
        // 所以 want_sig 此刻仍代表磁盘现状；包被外部改动则下次签不上 → 重扫（失败方向安全）。
        // 命中缓存（fresh_scan 为 None）与失败/取消都不动缓存。
        if matches!(result.outcome, Outcome::Finished) {
            if let Some(scan) = result.scan {
                *self.faces_cache.lock().unwrap() = Some(FaceIndex {
                    img_dir: self.params.img_dir.clone(),
                    scan,
                    sig: want_sig,
                });
                self.logger.info("replace", "头像包索引已回填缓存：下次替换同一目录可免重扫");
            }
        }
        // 快照预览数据源也在此刷新：成功则把刚写好的 config.xml 备份到该档快照位置并直填本次映射，
        // 无需再点「读取快照」；失败/取消不改 config.xml，已读的那份仍有效（只写不清）。
        if matches!(result.outcome, Outcome::Finished) {
            if let Some(snap_path) = self.snapshot_path.as_deref() {
                sync_group_snapshot(snap_path, &self.params.img_dir, &mapping, &self.snapshot_cache, &*self.logger);
            }
        }
        if matches!(result.outcome, Outcome::Finished) && mapping_empty {
            // 跑完却一条映射也没有：config.xml 会被写成空表，必须留 WARNING
            self.logger.warn(
                "replace",
                format!(
                    "映射结果为空：本次写入的 config.xml 不含任何映射（本轮名单 {} 条，多为「仅随机人」过滤掉了全部名单，或头像包内无图片）",
                    result.rtf_data.len()
                ),
            );
        }
        // 名单摘要随事件回传，前端不必再点「扫描RTF」；失败/取消为 None。
        let roster = result.roster;
        // 把结果映射为前端认的字符串；失败时额外记一条 ERROR 日志。
        let result_str = match result.outcome {
            Outcome::Finished => "finished",
            Outcome::Cancelled => "cancelled",
            Outcome::Failed(ref m) => {
                self.logger.error("replace", m.clone());
                "failed"
            }
        };
        // 收尾耗时（写两份缓存 + 同步快照）：这段在流水线「总耗时」之外，但它是 running 复位（按钮解禁）之前最后一段阻塞，单独记一条方便对比。
        self.logger.info("replace", format!("收尾完成：耗时 {:.1?}（写缓存 + 快照同步）", t_tail.elapsed()));
        // 先复位再 emit：因为 emit 可能被主线程按住，而界面解锁只认这次 finished 事件。
        self._running.release();
        // 名单来源由扫描命令记录，替换只消费缓存，不再回传 source。
        let _ = self.app.emit(
            "replace:finished",
            serde_json::json!({ "result": result_str, "roster": roster }),
        );
    }

    /// 线程 panic 后的补救：留 ERROR、作废被毒化的缓存、补发 finished{failed} 让前端解锁。
    /// 进度条会停在最后百分比而 replacing 已复位，不发事件前端就没机会把收尾态改成「失败」。
    fn on_panic(&self) {
        // 先复位：下面的日志写入与 emit 都可能卡在主线程序列上。
        self._running.release();
        let mut wiped: Vec<&str> = Vec::new();
        if wipe_if_poisoned(&self.rtf_cache) {
            wiped.push("名单");
            self.roster_gen.fetch_add(1, Ordering::SeqCst); // 作废即换代：在途分块读取据此重取
        }
        if wipe_if_poisoned(&self.mapping_cache) {
            wiped.push("映射");
        }
        if wipe_if_poisoned(&self.faces_cache) {
            wiped.push("头像包索引");
        }
        if wipe_if_poisoned(&self.snapshot_cache) {
            wiped.push("快照");
        }
        self.logger.error(
            "replace",
            format!(
                "替换线程发生 panic，本轮中止{}。请查看日志文件里的 panic 现场后重试。",
                if wiped.is_empty() {
                    "（共享缓存未受影响，保留原样）".to_string()
                } else {
                    format!("：已作废被毒化的缓存——{}", wiped.join("、"))
                },
            ),
        );
        let _ = self.app.emit("replace:finished", serde_json::json!({ "result": "failed", "roster": null }));
    }
}

/// 发起替换前的预检：本次会不会把本档既有映射清空，需要则让前端先确认。
///
/// 【只有 Generate 可能】Preserve 携带全部既有条目、Overwrite 保留名单外的球员，两者写出的文件
/// 都不可能比档景更空；「生成」从零起算，名单被筛空／包里没有图时就是一轮清空。非 Generate 因此
/// 连档景都不读，直接返回 needs_confirm=false。
/// 【为什么问在发起前，而不是等流水线报错】流水线的写前拦截（replace_flow::run_body）只会中止，
/// 于是「我就是要把这个 config.xml 清空」这个合法意图在应用里没有通路（绕过守卫只剩手工删档景文件）。
/// 预检把选择权前置：确认过的这一轮带 allow_blank 发起，那条拦截改为记 WARN 后照写。
/// 【条数优先取快照缓存】命中即免解析；未命中才整表解析（秒级阻塞），并按条数上报
/// 进度。所以本命令是 async —— 同步命令跑在主线程上，会把界面重绘和 task:progress 一起堵住。
#[tauri::command]
pub async fn preflight_replace(
    app: AppHandle,
    state: State<'_, AppState>,
    mode: String,
) -> Result<PreflightResult, String> {
    let none = || PreflightResult {
        needs_confirm: false,
        existing: 0,
    };
    if Mode::parse(&mode)? != Mode::Generate {
        return Ok(none());
    }
    // 判据源与 start_replace 完全一致：本档本组的档景路径（同一个 group_xml_path）。
    let snapshot_path = {
        let pm = state.pm.lock().unwrap();
        pm.cur_group.as_ref().map(|g| crate::paths::group_xml_path(&pm.user_cfg_path(), &pm.cur_prf, g))
    };
    // 还没有档景 = 本档在这个包从没换过脸，生成覆盖不掉任何东西。
    let Some(path) = snapshot_path.filter(|p| p.is_file()) else {
        return Ok(none());
    };
    // 缓存里正是这份档景（用户点过「读取快照」，或刚替换完自动同步）时条数白拿。
    // 锁在这里就释放：下面那条解析要跑上秒级，抱着锁会把替换收尾的同一把锁一起堵住。
    let cached = {
        let cache = state.snapshot_cache.lock().unwrap();
        cache.as_ref().filter(|c| c.xml_path == path.to_string_lossy()).map(|c| c.entries.len())
    };
    let existing = match cached {
        Some(n) => n,
        _ => {
            // 解析失败（档景读不出）直接 Err：预检的意义是「动手前把要丢多少说清楚」，
            // 说不清就不发起，而不是把「读不到」当成 0 条照常覆盖。
            let mut progress = TaskProgress::new(&app, "检查既有映射");
            let entries =
                xml_parser::parse_xml_entries_progress(&path, &mut |done, total| progress.report(done, total))?;
            progress.finish();
            entries.len()
        }
    };
    Ok(PreflightResult {
        needs_confirm: existing > 0,
        existing,
    })
}

/// 启动批量替换：校验参数后开一个后台线程跑流水线，避免阻塞界面。
/// app 用于在线程里向前端 emit 事件；args 是前端传来的参数。
#[tauri::command]
pub fn start_replace(app: AppHandle, state: State<'_, AppState>, args: ReplaceArgs) -> Result<(), String> {
    // 统一写锁：与自动替换/单人保存/切档切组共用同一个 running 标志。
    // 已被占用时不得用 swap 强行置位（那会把对方的锁「续租」），直接明确拒绝。
    let Some(running) = RunningGuard::acquire(&state.running) else {
        return Err(BUSY_WRITING.into());
    };
    // 从这里起下面的每条提前 return、以及后台线程的整个生命周期，都由这个守卫负责复位。
    state.cancel.store(false, Ordering::SeqCst);
    // 先取组目录与该档当前组的存档快照路径，随即释锁（不能把 Mutex 带进新线程）。
    // 快照路径用于替换成功后把新 config.xml 同步到该档快照位置。
    let (img_dir, snapshot_path) = {
        let pm = state.pm.lock().unwrap();
        let snap = pm.cur_group.as_ref().map(|g| crate::paths::group_xml_path(&pm.user_cfg_path(), &pm.cur_prf, g));
        (pm.cur_group.clone(), snap)
    };
    // 下面每条校验失败路径直接 return：running 由上面的守卫在 drop 时复位。
    let Some(img_dir) = img_dir else {
        return Err("请先选择头像包目录".into());
    };
    // 【输入就绪检测】替换只消费球员/职员缓存，不再自扫描 RTF/.fm：命令级先挡一次空缓存，
    // 与前端按钮禁用（rosterCacheReady）同一口径，避免在界面上绕开提示直接发起。
    if state.rtf_cache.lock().unwrap().is_empty() {
        return Err("球员/职员缓存为空，请先在「存档资料」运行游戏读取或扫描 .fm 存档".into());
    }
    let mode = Mode::parse(&args.mode)?;
    // 加载标准规则配置（用户可编辑 json，改坏 → 报错中止且错误含路径）。
    let rule_config = RuleConfig::load(&state.data_dir)?;
    // 名单由后台线程从既有缓存取（见 ReplaceCtx::body），命令主体不解析。
    // 「扫描头像」缓存命中同一目录**且目录签名一致**时才复用其索引（避免重复扫盘）；
    // 切组即失效；签名不一致（包内图片被增删改名）也重扫——宁可慢几秒，也不拿过期索引
    // 写出指向不存在图片的映射（那类错误完全静默，事后无从发现）。
    let params = ReplaceParams {
        img_dir,
        mode,
        filter_newgen: args.filter_newgen,
        allow_duplicates: args.allow_duplicates,
        save_backup: args.save_backup,
        allow_blank: args.allow_blank,
        pre_scan: None, // 由后台线程按「缓存命中 + 目录签名」填，见下
        // 保留/覆写的判据是本档本组的存档快照，不是包里的 live config.xml（live 全档共享，会残留别档内容）。
        source_xml: snapshot_path.clone(),
        rule_config,
        roster: Arc::new(Vec::new()),
        roster_meta: fallback_roster_meta(&[]),
    };
    // 句柄交给 ctx（Arc::clone 只涨引用计数）；running 守卫一起搬进线程，返回（正常或 unwind）时复位。
    let ctx = ReplaceCtx {
        app,
        logger: state.logger.clone(),
        cancel: state.cancel.clone(),
        _running: running,
        rtf_cache: state.rtf_cache.clone(),
        roster_gen: state.roster_gen.clone(),
        mapping_cache: state.mapping_cache.clone(),
        faces_cache: state.faces_cache.clone(), // 复用前比对 + 现场扫盘后回填，都在这份缓存上
        snapshot_cache: state.snapshot_cache.clone(), // 替换成功时同步刷新（快照预览的数据源）
        snapshot_path,
        roster_meta: state.roster_meta.clone(),
        params,
    };
    std::thread::spawn(move || {
        let mut ctx = ctx;
        // 【为什么要 catch_unwind】running 已由守卫复位，但 panic 若不接住就没人发 replace:finished，
        // 前端进度条会永远停在最后上报的那个百分比上（界面解锁与「失败」提示是两件事）。
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ctx.body())).is_err() {
            ctx.on_panic();
        }
    });
    Ok(())
}

/// 请求取消正在进行的替换。只把标志置 true，后台线程会在下一次检查时自行停下。
#[tauri::command]
pub fn cancel_replace(state: State<'_, AppState>) {
    state.cancel.store(true, Ordering::SeqCst);
    state.logger.info("replace", "用户请求取消");
}

// ===================== ⑤ 单人换脸与名单预览 ==========================================================================

// 名单分页查询参数 PlayerQuery 与筛选/排序/分页逻辑已下沉到 rtf_scanner::query_page（名单领域）。

/// 单人预览的返回体：球员资料 + 映射 + 实际图片路径（三者都可能为 None/null）。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerPreview {
    pub record: Option<PlayerRecord>,
    pub mapping: Option<MappingEntry>,
    pub image_path: Option<String>,
}

/// 单人换脸（对等旧版 PlayerService.replace_single_face）。只改 config.xml 里该 UID 那一行。
/// 支持标准一平铺：选中的图片在包根时，写入 from="图名"（ethnicity 为空串）。
/// 写锁内比对作用域：调用方确认落点时看到的是 (存档, 头像包)，与当前激活态必须一致。
/// 前端静置时切档/切组不会被写锁挡住，只有把期望值带进来才拦得住「看着 A 写进 B」。
fn ensure_write_scope(
    state: &State<'_, AppState>,
    expect_profile: Option<&str>,
    expect_group: Option<&str>,
) -> Result<(), String> {
    let (cur_profile, cur_group) = {
        let pm = state.pm.lock().unwrap();
        (pm.cur_prf.clone(), pm.cur_group.clone())
    };
    if let Some(want) = expect_profile.map(str::trim).filter(|s| !s.is_empty()) {
        if want != cur_profile {
            state.logger.warn(
                "write",
                format!("写档被拒绝：存档已切换（确认时 {want}，当前 {cur_profile}）"),
            );
            return Err(format!(
                "写入目标已变化：确认时是存档「{want}」，当前已切到「{cur_profile}」。请重新确认后再写入。"
            ));
        }
    }
    if let Some(want) = expect_group.map(str::trim).filter(|s| !s.is_empty()) {
        if Some(want) != cur_group.as_deref() {
            let now = cur_group.as_deref().unwrap_or("（未关联头像包）");
            state.logger.warn(
                "write",
                format!("写档被拒绝：头像包已切换（确认时 {want}，当前 {now}）"),
            );
            return Err(format!(
                "写入目标已变化：确认时的头像包已不再是当前头像包（当前：{now}）。请重新确认后再写入。"
            ));
        }
    }
    Ok(())
}

#[tauri::command]
pub fn replace_single_face(
    state: State<'_, AppState>,
    uid: String,
    image_path: String,
    save_backup: bool,
    // 点击「指定替换」时的作用域快照：写锁内比对，防止确认后切档把图写进另一个档
    expect_profile: Option<String>,
    expect_group: Option<String>,
) -> Result<bool, String> {
    // 单人微调会「快照恢复 → 改行 → 写回」，与批量替换/批次自动替换共用同一份 live config.xml。
    let Some(_write_guard) = RunningGuard::acquire(&state.running) else {
        state.logger.warn("viewer", "单人换脸被拒绝：其他写档任务正在进行");
        return Err(BUSY_WRITING.into());
    };
    ensure_write_scope(&state, expect_profile.as_deref(), expect_group.as_deref())?;
    // 手动「单人微调」只改已有映射行；没有该 UID 就报未命中，不擅自给包加行。
    replace_single_face_impl(&state, uid, image_path, save_backup, false)
}

/// 单人换脸主体。`insert_missing=true`（仅「保存并替换」传）时，映射表没有该 UID 就追加一条新记录。
/// 【调用约定】调用方必须已持有 `RunningGuard`（写锁），本函数不再自行检查/占用。
fn replace_single_face_impl(
    state: &State<'_, AppState>,
    uid: String,
    image_path: String,
    save_backup: bool,
    insert_missing: bool,
) -> Result<bool, String> {
    let uid = uid.trim().to_string();
    // 先取当前组目录（parse_image_path_in_pack 需要它来判定"图片是否在包根"）。
    let img_dir = {
        let pm = state.pm.lock().unwrap();
        pm.cur_group.clone().ok_or("当前没有选中组")?
    };
    let Some((pack, image)) = xml_parser::parse_image_path_in_pack(&img_dir, &image_path) else {
        return Err("所选图片不在当前头像包内（或文件不存在），请从当前头像包目录或其子目录中选择图片".into());
    };
    let hit = apply_single_entry(state, &img_dir, &uid, &pack, &image, save_backup, insert_missing, true)?;
    if hit {
        state.logger.info("viewer", format!("单人换脸 {uid} → {}", xml_parser::record_from(&pack, &image)));
    }
    // 未命中时 single_replacement 已经 WARN 过「文件未改动」，这里不能再报成功。
    Ok(hit)
}

/// 单人映射写盘的公共三步链（换脸与还原共用）：
///   ① 本档快照归位 live —— live config.xml 全档共享，切档 restore 有静默跳过分支，
///      跳过时 live 可能还是别档内容；先按本档快照覆盖一遍，这行改写才落在本档现有映射上。
///      快照不存在＝本档在此目录没有历史，live 归谁无从判断，宁可不改（报错让用户先跑替换）。
///   ② 只改该 UID 一行（`single_replacement` 自己负责写前备份轮转与原子写）。
///   ③ 命中后同步内存映射缓存 + 本档快照 —— 快照是下一轮 Preserve/Overwrite 的判据源，
///      不写回的话下一轮替换仍按改写前的快照判断。
/// `rotate_snapshot`：写回快照时是否轮转备份。普通写档要（留一份「写之前」给还原用），
/// 还原本身不要（否则它把自己刚还原出来的状态压成新栈顶，连点就在两态间来回切）。
/// 【调用约定】调用方必须已持有 `RunningGuard`（写锁），本函数不再自行检查/占用。
fn apply_single_entry(
    state: &State<'_, AppState>,
    img_dir: &str,
    uid: &str,
    pack: &str,
    image: &str,
    save_backup: bool,
    insert_missing: bool,
    rotate_snapshot: bool,
) -> Result<bool, String> {
    let snap = {
        let pm = state.pm.lock().unwrap();
        crate::paths::group_xml_path(&pm.user_cfg_path(), &pm.cur_prf, img_dir)
    };
    if !snap.is_file() {
        state.logger.warn("viewer", "单人换脸已跳过：当前档在此头像包目录下还没有存档快照");
        return Err("当前存档在此头像包目录下还没有存档快照，无法确定本档的现有映射。请先执行一次替换后再微调。".into());
    }
    // 【原子恢复】目标是用户头像包里的 config.xml，直接 copy 是截断覆写：中途失败会让整包无脸，
    // 而这里的失败本就只 WARN 后继续（见下），更不该把用户文件写成半截。
    if let Err(e) = crate::json_store::copy_atomic(&snap, &Path::new(img_dir).join("config.xml")) {
        // 恢复失败不致命，退化为在 live 现况上改，但必须留痕。
        state.logger.warn("viewer", format!("单人换脸前恢复本档现有映射失败，将按头像包当前内容继续：{e}"));
    }
    let hit = xml_parser::single_replacement(uid, pack, image, Path::new(img_dir), save_backup, insert_missing)?;
    if hit {
        // 同步内存映射缓存，保证预览与实际一致。
        let mut cache = state.mapping_cache.lock().unwrap();
        match cache.iter_mut().find(|m| m.uid == uid) {
            Some(m) => {
                m.ethnicity = pack.to_string(); // 平铺时为空串，正常
                m.image = image.to_string();
            }
            // 新增行：缓存里也没有，补进去；否则预览还要等下一次整表解析才认。
            None => cache.push(MappingEntry {
                uid: uid.to_string(),
                ethnicity: pack.to_string(),
                image: image.to_string(),
            }),
        }
        drop(cache); // 下面要锁 snapshot_cache，先放开这把，避免无谓的嵌套持锁
        sync_live_to_snapshot(state, &snap, img_dir, uid, pack, image, rotate_snapshot);
    }
    Ok(hit)
}

/// 还原替换：沿「本档本组快照备份链」逐级往回退，**点一次退一步**。
///
/// 【备份链】overwrite_snapshot 每次写档前把旧快照轮转成 `<stem>_backup_<ts>.xml`
/// （保留 BACKUP_KEEP 份），文件名含时间戳，字典序即时间序：末位是「最近一次写档之前」的状态，
/// 再往前依次是更早各轮写档之前的状态。这条链就是回退的对象。
///
/// 【每次点击】第一次点：取链尾（最新备份）写回，同时**把「点还原之前」的状态压栈**——
/// 那是整条链里唯一不会自己留在备份中的状态（它就是当下的快照），不压就会永久丢失；
/// 之后每点一次：取「上次那份的更早一份」写回，**不压栈**（回退过程中产生的中间态若也压栈，
/// 会把备份链搅乱，且下一次取「更早一份」就取不准了）。取不到更早的备份时返回 None。
///
/// 【为什么要会话游标】不能靠「取最新备份」推断上次退到哪：第一次点压栈后栈顶变成
/// 「还原前」那份（比刚退到的目标还新），再按最新取就会原地打转——这正是 A↔B 循环 bug 的根。
/// 游标记 (上次目标, 当时的栈顶)；栈顶若被新的写档换掉，说明历史已往前走，旧链作废、重新从栈顶开始。
///
/// 返回 Ok(None) = 已退到最早的一份备份；Ok(Some(record)) = 本次退到的映射。
#[tauri::command]
pub fn restore_single_face(
    state: State<'_, AppState>,
    uid: String,
    save_backup: bool,
    // 与换脸同一套作用域快照：确认时是哪个档/包，写锁内必须仍然是它
    expect_profile: Option<String>,
    expect_group: Option<String>,
) -> Result<Option<String>, String> {
    let Some(_write_guard) = RunningGuard::acquire(&state.running) else {
        state.logger.warn("viewer", "还原替换被拒绝：其他写档任务正在进行");
        return Err(BUSY_WRITING.into());
    };
    ensure_write_scope(&state, expect_profile.as_deref(), expect_group.as_deref())?;
    let uid = uid.trim().to_string();
    if uid.is_empty() {
        return Err("没有选中球员，无法还原".into());
    }
    let (prf, img_dir, snap) = {
        let pm = state.pm.lock().unwrap();
        let group = pm.cur_group.clone().ok_or("当前没有选中组")?;
        let snap = crate::paths::group_xml_path(&pm.user_cfg_path(), &pm.cur_prf, &group);
        (pm.cur_prf.clone(), group, snap)
    };
    if !snap.is_file() {
        return Err("当前存档在此头像包目录下还没有存档快照，没有可还原的历史。请先执行一次替换。".into());
    }
    // 备份链（升序，末位＝最近一次写档之前）
    let list = snapshot_backups(&snap);
    if list.is_empty() {
        return Err("还没有可还原的快照备份：本档在这个头像包目录下还没写入过。".into());
    }
    let key = RestoreKey { prf, group: img_dir.clone(), uid: uid.clone() };
    let cursor = state.restore_cursor.lock().unwrap().get(&key).cloned();
    let (backup, push) = match next_restore_target(&list, cursor.as_ref()) {
        RestoreStep::Start(p) => (p, true), // 回退起点：压栈保存「点还原之前」的状态
        RestoreStep::Older(p) => (p, false), // 继续往回退：不再压栈
        RestoreStep::Exhausted => {
            state.logger.info("viewer", format!("还原替换 {uid} 跳过：已经退到最早的一份快照备份"));
            return Ok(None);
        }
    };
    // 备份里那一行才是「那一轮写档之前」的内容。UID 可能带 newgen 前缀，按变体兜底找。
    let entries = xml_parser::parse_xml(&backup).map_err(|e| format!("读取快照备份失败：{e}"))?;
    let Some((line_uid, entry)) = xml_parser::with_newgen_prefix_variants(&uid)
        .iter()
        .find_map(|k| entries.get(k).map(|e| (k.clone(), e.clone())))
    else {
        return Err(format!(
            "这份快照备份里没有 UID {uid} 的映射行，无法还原（该行可能是在更晚的写档里才建立的）"
        ));
    };
    // 【图还在不在】快照记的图可能已被删除/改名（用户整理过头像包），写回一条指向空文件的映射
    // 在 FM 里就是「有映射但没脸」，比拒绝还原更糟。
    if xml_parser::resolve_image_file(Path::new(&img_dir), &entry.ethnicity, &entry.image).is_none() {
        return Err(format!(
            "这份快照备份里的图「{}」已不在头像包内，无法还原",
            xml_parser::record_from(&entry.ethnicity, &entry.image)
        ));
    }
    if !apply_single_entry(&state, &img_dir, &line_uid, &entry.ethnicity, &entry.image, save_backup, false, push)? {
        return Err(format!("config.xml 中未找到 UID {uid} 的映射行，未做修改"));
    }
    // 压栈后栈顶会变（新备份 = 点还原之前的状态），游标记「现在的」栈顶，下次才不会被误判成「历史变了」
    let newest_now = newest_snapshot_backup(&snap).unwrap_or_else(|| backup.clone());
    state.restore_cursor.lock().unwrap().insert(key, RestoreCursor { target: backup, newest: newest_now });
    let record = xml_parser::record_from(&entry.ethnicity, &entry.image);
    state.logger.info(
        "viewer",
        format!(
            "还原替换 {uid} → {record}{}",
            if push { "（回退起点：已把还原前的状态压入备份栈）" } else { "（沿备份链再退一步）" }
        ),
    );
    Ok(Some(record))
}

/// 「还原替换」回退链的游标键：同一球员在不同档/不同头像包下是各自独立的链。
#[derive(PartialEq, Eq, Hash, Clone)]
pub(crate) struct RestoreKey {
    prf: String,
    group: String,
    uid: String,
}

/// 回退链进度：`target` = 上次退到的那份备份，`newest` = 当时备份链的栈顶。
/// 栈顶一变（有新的写档/轮转）说明不再是同一条链，游标随之作废、重新从栈顶开始。
#[derive(Clone)]
pub(crate) struct RestoreCursor {
    target: PathBuf,
    newest: PathBuf,
}

/// 回退链的一步（纯函数，便于把「一次退一格」写成回归测试）。
enum RestoreStep {
    /// 从栈顶开始：取这份备份写回，并压栈（保存「点还原之前」的状态）
    Start(PathBuf),
    /// 继续往回退：取这份更早的备份写回，不压栈
    Older(PathBuf),
    /// 已退到最早的备份
    Exhausted,
}

fn next_restore_target(list: &[PathBuf], cursor: Option<&RestoreCursor>) -> RestoreStep {
    let Some(top) = list.last() else { return RestoreStep::Exhausted };
    let Some(cursor) = cursor else { return RestoreStep::Start(top.clone()) };
    // 栈顶变了 = 期间有过新的写档（换脸/重掷/批量），旧游标那段历史不再是「最近一次写档之前」
    if *top != cursor.newest {
        return RestoreStep::Start(top.clone());
    }
    match list.iter().position(|p| *p == cursor.target) {
        // 已退到链尾。游标那份被轮转删掉时也按「没有更早的」处理：轮转只在写档时发生，那会先命中上面的栈顶判断
        Some(0) | None => RestoreStep::Exhausted,
        Some(i) => RestoreStep::Older(list[i - 1].clone()),
    }
}

/// 本快照的备份链（`<stem>_backup_<时间戳>.xml`，文件名含时间戳，字典序即时间序，末位最新）。
fn snapshot_backups(snap: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(stem)) = (snap.parent(), snap.file_stem()) else { return Vec::new() };
    let prefix = format!("{}_backup_", stem.to_string_lossy());
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut list: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            n.starts_with(&prefix) && n.ends_with(".xml")
        })
        .collect();
    list.sort();
    list
}

/// 最新的快照备份（备份链末位）。取不到父目录/没有备份时返回 None，由调用方决定报什么错。
fn newest_snapshot_backup(snap: &Path) -> Option<PathBuf> {
    snapshot_backups(snap).pop()
}

/// 单人微调后把 live config.xml 同步到 `snap`（本档该组快照），并就地更新快照预览缓存那一条。
/// `snap` 必须来自 paths::group_xml_path（与快照预览、收尾同步同一口径）。
/// `rotate` = 覆盖前是否轮转一份备份：普通写档要，还原不要（见 restore_single_face 的连点说明）。
fn sync_live_to_snapshot(
    state: &State<'_, AppState>,
    snap: &Path,
    img_dir: &str,
    uid: &str,
    pack: &str,
    image: &str,
    rotate: bool,
) {
    // 【原子写档景】快照是 Preserve/Overwrite 的判据源，截断写坏了它＝下次替换按半截映射判断；
    // 覆盖前同样先轮转备份旧的那一份（见 xml_parser::overwrite_snapshot）。
    let src = Path::new(img_dir).join("config.xml");
    let written = if rotate {
        xml_parser::overwrite_snapshot(&src, snap)
    } else {
        xml_parser::overwrite_snapshot_no_backup(&src, snap)
    };
    match written {
        Ok(_) => {
            // 预览缓存按路径命中：路径一致时就地改这一条（条目顺序不变，其余字段原样）。
            // 路径不符/缓存为空则不动——查询侧发现路径不匹配会按请求路径重读兜底，不会展示错数据。
            let snap_str = snap.to_string_lossy().to_string();
            let mut cache = state.snapshot_cache.lock().unwrap();
            if let Some(c) = cache.as_mut() {
                if c.xml_path == snap_str {
                    match c.entries.iter_mut().find(|e| e.uid == uid) {
                        Some(e) => {
                            e.ethnicity = pack.to_string();
                            e.image = image.to_string();
                        }
                        // 新增行：快照缓存里也没有，补进去（快照文件本身已整份覆盖为 live）。
                        None => c.entries.push(MappingEntry {
                            uid: uid.to_string(),
                            ethnicity: pack.to_string(),
                            image: image.to_string(),
                        }),
                    }
                }
            }
        }
        Err(e) => state.logger.warn("viewer", format!("单人换脸同步存档快照失败：{e}")),
    }
}

/// 单人重掷：把抽图阶段单独跑在这 1 名球员上，重新抽图覆盖其现有映射行，其余行不动。
/// 语义固定为「重抽」，不跟随替换面板的模式/选项：面板默认「保留」，对已有映射的球员重跑等于空操作，
/// 「重掷」会失去撤销手动指定的意义（过滤也会把按钮变成静默空操作）。
#[tauri::command]
pub fn reset_single_face(
    state: State<'_, AppState>,
    uid: String,
    save_backup: bool,
    expect_profile: Option<String>,
    expect_group: Option<String>,
) -> Result<bool, String> {
    let uid = uid.trim().to_string();
    // 重掷同样「快照恢复 → 抽图 → 写回」，与批量替换/批次自动替换共用写锁。
    let Some(_write_guard) = RunningGuard::acquire(&state.running) else {
        state.logger.warn("viewer", "单人重掷被拒绝：其他写档任务正在进行");
        return Err(BUSY_WRITING.into());
    };
    ensure_write_scope(&state, expect_profile.as_deref(), expect_group.as_deref())?;
    let img_dir = {
        let pm = state.pm.lock().unwrap();
        pm.cur_group.clone().ok_or("当前没有选中组")?
    };
    // 判据与归位同 replace_single_face：先按本档快照恢复 live 再抽图；快照不存在则让用户先跑一次替换。
    let snap = {
        let pm = state.pm.lock().unwrap();
        crate::paths::group_xml_path(&pm.user_cfg_path(), &pm.cur_prf, &img_dir)
    };
    if !snap.is_file() {
        state.logger.warn("viewer", "单人重掷已跳过：当前档在此头像包目录下还没有存档快照");
        return Err("当前存档在此头像包目录下还没有存档快照，无法确定本档的现有映射。请先执行一次替换后再微调。".into());
    }
    if let Err(e) = crate::json_store::copy_atomic(&snap, &Path::new(&img_dir).join("config.xml")) {
        state.logger.warn("viewer", format!("单人重掷前恢复本档现有映射失败，将按头像包当前内容继续：{e}"));
    }
    // 抽图对象是名单记录（规则检索靠国籍/种族码），从名单缓存取；两种 UID 形态都试。
    let record = {
        let variants = xml_parser::with_newgen_prefix_variants(&uid);
        let cache = state.rtf_cache.lock().unwrap();
        cache.iter().find(|p| variants.contains(&p.uid)).cloned()
    };
    let Some(record) = record else {
        return Err("名单缓存中找不到该球员，请先扫描RTF名单（或重新执行一次替换）后再重掷".into());
    };
    let rule_config = RuleConfig::load(&state.data_dir)?;
    // 包索引按目录 + 签名命中即复用；未命中现场扫盘并回填（与替换流水线同口径）。
    let want_sig = facepack_scanner::pack_sig(&img_dir);
    let scan = {
        let hit = state
            .faces_cache
            .lock()
            .unwrap()
            .as_ref()
            .filter(|c| c.img_dir == img_dir)
            .filter(|c| c.sig.is_some() && c.sig == want_sig)
            .map(|c| c.scan.clone());
        match hit {
            Some(scan) => scan,
            None => {
                let scan =
                    Arc::new(facepack_scanner::scan_pack_progress(&img_dir, &mut |_, _| {}, &AtomicBool::new(false))?);
                *state.faces_cache.lock().unwrap() = Some(FaceIndex {
                    img_dir: img_dir.clone(),
                    scan: scan.clone(),
                    sig: want_sig,
                });
                scan
            }
        }
    };
    let mut mapper = FaceMapper::from_scan(&scan, &rule_config, Some(snap.clone()))?;
    // 标准规则清单外（未实现抽图规则）与批量替换同口径拦截。
    if let facepack_scanner::PackLayout::Standard { standard, .. } = mapper.layout {
        if !templates::IMPLEMENTED_STANDARDS.contains(&standard) {
            return Err(format!("标准{standard}的抽图规则暂未实现，无法重掷该球员"));
        }
    }
    let mapping = mapper
        .generate_mapping(
            std::slice::from_ref(&record),
            Mode::Generate,          // 固定重抽：无视该球员的现有映射，从零抽一张
            true,                    // 单人视角没有同轮球员占用图片，复用恒放开
            &AtomicBool::new(false), // 单人重抽没有取消入口，恒不取消
            &mut |_, _, _| {},
            &*state.logger,
        )
        .ok_or("单人重掷被取消")?; // cancel 恒为 false，实际走不到
    let Some(entry) = mapping.first() else {
        // 1 人名单映射为空＝没抽到图（多为包内无可用图片），facemap 已留痕。
        return Err("未能为该球员重新抽到图（详见日志）".into());
    };
    // 写入复用单人换脸的逐行改写（只动该 UID 那一行）；未命中（live 里没有他的行）原样返回 false。
    let hit = xml_parser::single_replacement(
        &entry.uid,
        &entry.ethnicity,
        &entry.image,
        Path::new(&img_dir),
        save_backup,
        false,
    )?;
    if hit {
        // 与 replace_single_face 同一套收尾：内存映射缓存就地改 + 写回本档快照。
        let mut cache = state.mapping_cache.lock().unwrap();
        for m in cache.iter_mut() {
            if m.uid == entry.uid {
                m.ethnicity = entry.ethnicity.clone();
                m.image = entry.image.clone();
                break;
            }
        }
        drop(cache);
        sync_live_to_snapshot(&state, &snap, &img_dir, &entry.uid, &entry.ethnicity, &entry.image, true);
        state.logger.info(
            "viewer",
            format!("单人重掷 {} → {}", entry.uid, xml_parser::record_from(&entry.ethnicity, &entry.image)),
        );
    }
    Ok(hit)
}

/// 单人预览：按优先级拼出 ① 映射缓存 → ② 本档本组快照（缓存命中同路径免整表解析）→ ③ 包内实际图片 → ④ 名单资料。
/// 读快照而非 live config.xml：替换判据同源，避免拿别档的映射显示本档抽图结果；快照不存在则保持 None。
/// 【为什么是 async】缓存未命中时要整表解析快照（大档 1 s 以上）。同步命令在主线程执行，
/// 会把窗口重绘与进度事件一起按住（见「改后端的检查清单」的同步命令禁令），故放到异步线程执行。
#[tauri::command]
pub async fn preview_player(state: State<'_, AppState>, uid: String) -> Result<PlayerPreview, String> {
    let uid = uid.trim().to_string();
    // UID 可能带 r- 也可能不带，两种形态都试。
    let variants = xml_parser::with_newgen_prefix_variants(&uid);
    // 1) 先从最近一次批量映射缓存里找。
    let mut mapping = {
        let cache = state.mapping_cache.lock().unwrap();
        cache.iter().find(|m| variants.contains(&m.uid)).cloned()
    };
    let pm = state.pm.lock().unwrap();
    // 2) 缓存未命中就读本档本组快照——与替换判据同源；不读 live config.xml（全档共享，可能残留别档内容）。
    if mapping.is_none() {
        if let Some(g) = &pm.cur_group {
            let snap = crate::paths::group_xml_path(&pm.user_cfg_path(), &pm.cur_prf, g);
            let snap_str = snap.to_string_lossy().to_string();
            // 快照预览缓存命中同一路径时直接查（大快照整表解析要 1 s 以上，同步命令能省则省）；否则读文件兜底。
            mapping = {
                let cache = state.snapshot_cache.lock().unwrap();
                cache
                    .as_ref()
                    .filter(|c| c.xml_path == snap_str)
                    .and_then(|c| c.entries.iter().find(|e| variants.contains(&e.uid)).cloned())
            };
            if mapping.is_none() && snap.is_file() {
                if let Ok(xml) = xml_parser::parse_xml(&snap) {
                    mapping = variants.iter().find_map(|u| xml.get(u).cloned());
                }
            }
        }
    }
    // 3) 根据映射解析实际图片文件路径（供前端加载显示）。
    let image_path = mapping.as_ref().and_then(|m| {
        let g = pm.cur_group.as_ref()?;
        xml_parser::resolve_image_file(Path::new(g), &m.ethnicity, &m.image)
    });
    // 4) RTF 球员资料缓存（展示国籍/姓名等）。
    let record = {
        let cache = state.rtf_cache.lock().unwrap();
        cache.iter().find(|p| variants.contains(&p.uid)).cloned()
    };
    Ok(PlayerPreview {
        record,
        mapping,
        image_path,
    })
}

/// 名单预览「头像」列：按一页 UID 批量取头像绝对路径（一次 IPC）。
/// 查找口径与单人预览同源：映射缓存 → 本档本组快照（缓存命中同路径免解析）→ 读快照兜底 → 包内实际文件。
/// 【为什么是批量】：名单「头像」列原文导出恒为空，只能按 UID 反查；逐行调用还会把整表解析重复多遍。
/// 映射缺失/图片不在包内/未选组 → null。未命中缓存时会读整表（秒级），故为 async；函数内不跨 await 持锁。
#[tauri::command]
pub async fn query_avatars(
    state: State<'_, AppState>,
    uids: Vec<String>,
) -> Result<std::collections::HashMap<String, Option<String>>, String> {
    // 先按「全部无头像」铺底；下面只覆盖命中的（未选组、没读过快照时就是这个结果）。
    let mut out: std::collections::HashMap<String, Option<String>> = uids.iter().map(|u| (u.clone(), None)).collect();
    let Some(img_dir) = state.pm.lock().unwrap().cur_group.clone() else {
        return Ok(out); // 未选组：没有头像包可解析
    };
    // 变体 → 原始 UID：同一球员在缓存里可能带 r- 也可能不带（与单人预览同一口径）。
    let mut variants: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for uid in &uids {
        for v in xml_parser::with_newgen_prefix_variants(uid.trim()) {
            variants.entry(v).or_insert_with(|| uid.clone());
        }
    }
    // 命中表：原始 UID → 映射（三级来源依次补，先到先得，与单人预览的优先级一致）。
    let mut found: std::collections::HashMap<String, MappingEntry> = std::collections::HashMap::new();
    // 1) 最近一次解析/替换的映射缓存（一趟扫完所有候选）。
    {
        let cache = state.mapping_cache.lock().unwrap();
        for m in cache.iter() {
            if let Some(orig) = variants.get(&m.uid) {
                found.entry(orig.clone()).or_insert_with(|| m.clone());
            }
        }
    }
    if found.len() < uids.len() {
        // 2) 本档本组的存档快照：快照预览缓存里正好是这份时直接查（路径命中，免解析）。
        let snap = {
            let pm = state.pm.lock().unwrap();
            crate::paths::group_xml_path(&pm.user_cfg_path(), &pm.cur_prf, &img_dir)
        };
        let snap_str = snap.to_string_lossy().to_string();
        {
            let cache = state.snapshot_cache.lock().unwrap();
            if let Some(c) = cache.as_ref().filter(|c| c.xml_path == snap_str) {
                for m in c.entries.iter() {
                    if let Some(orig) = variants.get(&m.uid) {
                        found.entry(orig.clone()).or_insert_with(|| m.clone());
                    }
                }
            }
        }
        // 3) 仍未命中且快照文件在：读一次整表兜底（整批最多解析一次，绝不按 UID 重复解析）。
        if found.len() < uids.len() && snap.is_file() {
            if let Ok(xml) = xml_parser::parse_xml(&snap) {
                for uid in &uids {
                    if found.contains_key(uid) {
                        continue;
                    }
                    if let Some(m) = xml_parser::with_newgen_prefix_variants(uid.trim()).iter().find_map(|v| xml.get(v))
                    {
                        found.insert(uid.clone(), m.clone());
                    }
                }
            }
        }
    }
    // 4) 命中的映射 → 头像包内的实际图片文件（只对当前页这几条探测扩展名）。
    let root = Path::new(&img_dir);
    for (uid, entry) in found {
        out.insert(uid, xml_parser::resolve_image_file(root, &entry.ethnicity, &entry.image));
    }
    Ok(out)
}

/// 名单预览取全量（解析一次进 rtf_cache）；分页/筛选/排序都在前端做。
/// 【回归基准】前端改走分块聚合（query_players_chunk）后本命令保留：比对缓存条数、
/// 验证分块完整性的基准与单测入口，不再由前端调用。
#[allow(dead_code)] // 已从 invoke_handler 摘除，仅保留函数供测试/内部复用
#[tauri::command]
pub fn query_players(state: State<'_, AppState>) -> Vec<PlayerRecord> {
    state.rtf_cache.lock().unwrap().as_ref().clone()
}

/// 分块查询返回体：一批名单记录 + 缓存总条数 + 缓存代次。前端逐块校验 total 与 generation
/// 一致（generation 能发现同条数重填），聚合完才上屏。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerChunk {
    pub items: Vec<PlayerRecord>,
    pub total: usize,
    pub generation: u64,
}

/// 名单预览分块取数：`limit` 夹到 1..=65536（是传输块大小，与 UI 每页行数无关）；
/// `offset >= total` 返回空 items 且 total 不变（换代竞争下前端据 total + generation 判重取）；
/// 锁内对缓存切片、只 clone 当块，避免整份大名单逐次复制。
/// 【为什么是 async】同步命令在主线程执行：十几万行连续分块时，克隆与响应序列化会把
/// GUI 线程占满，期间界面整体发卡。放后台线程只影响这一条命令。
#[tauri::command]
pub async fn query_players_chunk(
    state: State<'_, AppState>,
    offset: usize,
    limit: usize,
) -> Result<PlayerChunk, String> {
    let cache = Arc::clone(&state.rtf_cache);
    let gen = Arc::clone(&state.roster_gen);
    tauri::async_runtime::spawn_blocking(move || query_players_chunk_of(&cache, &gen, offset, limit))
        .await
        .map_err(|e| format!("名单分块读取的后台线程异常退出：{e}"))
}

/// query_players_chunk 的切片主体（State 不可在单测构造，抽出可测部分锁死边界行为）。
/// 代次在缓存锁内读：写侧「换内容 + 抬代次」同锁完成，故 (切片, 代次) 必属同一代。
fn query_players_chunk_of(
    cache: &Mutex<Arc<Vec<PlayerRecord>>>,
    gen: &AtomicU64,
    offset: usize,
    limit: usize,
) -> PlayerChunk {
    let lim = limit.clamp(1, 65536);
    let cache = cache.lock().unwrap();
    let generation = gen.load(Ordering::SeqCst);
    let total = cache.len();
    let items = if offset >= total {
        Vec::new()
    } else {
        cache[offset..(offset + lim).min(total)].to_vec()
    };
    PlayerChunk { items, total, generation }
}

/// 按 uid 批量取球员记录（队列坞条目行的身份信息：年龄/所在地帮认人）。
/// 【为什么批量】：原先逐条调 query_players，N 条 = N 次 IPC + N×M 线扫；这里一次 IPC、一遍哈希命中。
/// 在锁内过滤、只克隆命中行（N 条），避免 clone 整份大名单；未命中的 uid 直接缺席，缓存未填时返回空表。
#[tauri::command]
pub fn query_players_by_uids(state: State<'_, AppState>, uids: Vec<String>) -> Vec<PlayerRecord> {
    let want: std::collections::HashSet<&str> = uids.iter().map(|s| s.as_str()).collect();
    state.rtf_cache.lock().unwrap().iter().filter(|r| want.contains(r.uid.as_str())).cloned().collect()
}

/// 把名单「头像」列原文解析成当前头像包内的实际图片路径（找不到返回 null）。
/// 先走确定性路径探测（xml_parser::resolve_avatar_path）；裸词干在包根没命中时，
/// 再借「扫描头像」的递归索引在全部子/孙目录里找同名图（缓存缺失/切组则不做递归，避免现场扫盘卡顿）。
/// 前端已无调用点（名单头像列统一走 `query_avatars` 批量取），保留给内部复用。
#[allow(dead_code)] // 已从 invoke_handler 摘除，仅保留函数供测试/内部复用
#[tauri::command]
pub fn resolve_avatar(state: State<'_, AppState>, avatar: String) -> Result<Option<String>, String> {
    let avatar = avatar.trim();
    if avatar.is_empty() {
        return Ok(None);
    }
    let pm = state.pm.lock().unwrap();
    let img_dir = pm.cur_group.clone().ok_or("请先选择头像包目录")?;
    drop(pm); // 与后续 faces_cache 是两把锁，显式提前释放避免嵌套持锁。
              // 1) 绝对路径 / 相对包根（含补扩展名）。
    if let Some(p) = xml_parser::resolve_avatar_path(Path::new(&img_dir), avatar) {
        return Ok(Some(p));
    }
    // 2) 裸词干（无分隔符、无扩展名）才允许递归兜底；带路径的输入已在上面按其指定位置探测过。
    if !xml_parser::is_bare_stem(avatar) {
        return Ok(None);
    }
    let cache = state.faces_cache.lock().unwrap();
    let Some(idx) = cache.as_ref().filter(|c| c.img_dir == img_dir) else {
        return Ok(None); // 没有同目录的扫描索引：提示用户可先「扫描头像」，不在悬停时现场扫大包
    };
    // 递归兜底的目录选取策略在 PackScan::find_stem_dir（按字典序取最前命中目录）。
    if let Some(dir) = idx.scan.find_stem_dir(avatar) {
        if let Some(p) = xml_parser::resolve_image_file(Path::new(&img_dir), dir, avatar) {
            return Ok(Some(p));
        }
    }
    Ok(None)
}

// ===================== ⑥ 快照与工作区文件 ============================================================================

/// 「读取快照」返回摘要：快照里的映射总条数。
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotInfo {
    pub total: usize,
}

// 快照预览的 SnapshotEntry / SnapshotQuery 及筛选分页逻辑已下沉到 xml_parser（config.xml 映射领域）。

/// 「读取快照」：解析存档 XML 快照（config.xml 的存档副本）并缓存有序条目，供「快照预览」分页查询。
/// xml_path 由前端传当前展示档的快照全路径（浏览态自洽）；每次点击都重读文件，展示最新内容。大快照解析耗时，故 async。
#[tauri::command]
pub async fn read_snapshot(
    app: AppHandle,
    state: State<'_, AppState>,
    xml_path: String,
) -> Result<SnapshotInfo, String> {
    let path = PathBuf::from(&xml_path);
    if !path.is_file() {
        return Err("存档 XML 快照尚未生成（请先执行一次替换）".into());
    }
    // 进度以「映射条数」为单位（解析前先数一遍条目拿到分母，见 parse_xml_entries_progress）。
    let mut progress = TaskProgress::new(&app, "读取快照");
    let t = Instant::now(); // 快照整表重解析的耗时口径（替换收尾同步的同一段代码）
    let total = cache_snapshot(&state.snapshot_cache, &path, &mut |done, total| progress.report(done, total))?;
    state.logger.info("scan", format!("读取快照完成：{total} 条映射，耗时 {:.1?}", t.elapsed()));
    progress.finish();
    Ok(SnapshotInfo { total })
}

/// 解析快照并写入快照缓存，返回条目数。两条路径共用：「读取快照」命令与替换收尾的自动同步。
/// 缓存存的是传入路径的字符串形式，前端两处都来自同一套 group_xml_path，查询时按此比对命中。
fn cache_snapshot(
    cache: &Mutex<Option<SnapshotCache>>,
    xml_path: &Path,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<usize, String> {
    let entries = xml_parser::parse_xml_entries_progress(xml_path, progress)?;
    let total = entries.len();
    *cache.lock().unwrap() = Some(SnapshotCache {
        xml_path: xml_path.to_string_lossy().to_string(),
        entries,
    });
    Ok(total)
}

/// 替换收尾：把刚写入的 config.xml 备份到该档快照位置，并把本次映射直填进快照缓存（预览无需再点「读取快照」）。
/// 不回读的理由：write_xml 按传入顺序写、解析按文件顺序读，直填与重解析逐条相同（有单测守着），
/// 省掉一次整表解析（15 万行约 1.5 s）与「刚写完立刻读回来可能未落盘」的不确定性（NAS / 杀软实时扫描）。
/// 拷贝失败只记 WARNING：快照新旧不影响本次替换的结论（config.xml 已写好）。
fn sync_group_snapshot(
    snapshot_path: &Path,
    img_dir: &str,
    mapping: &[MappingEntry],
    cache: &Mutex<Option<SnapshotCache>>,
    logger: &impl LogSink,
) {
    let src = Path::new(img_dir).join("config.xml");
    // 计时只覆盖拷贝一步（不含映射回读/重解析）——这条日志的数值应明显偏小。
    let t_sync = Instant::now();
    if !src.is_file() {
        return; // 没有 config.xml（替换成功时必有，这里只做防御）
    }
    if let Some(p) = snapshot_path.parent() {
        if let Err(e) = std::fs::create_dir_all(p) {
            logger.write(log::Level::Warn, "replace", format!("创建快照目录失败：{e}"));
            return;
        }
    }
    // 覆盖旧档景前先轮转备份到同目录（三处覆盖点同此一条路径，见 xml_parser::overwrite_snapshot）。
    if let Err(e) = xml_parser::overwrite_snapshot(&src, snapshot_path) {
        logger.write(log::Level::Warn, "replace", format!("同步存档快照失败：{e}"));
        return;
    }
    // 直填：缓存里的映射就是刚写进快照的那份，路径与「读取快照」命令一致（同一个 group_xml_path）。
    let total = mapping.len();
    *cache.lock().unwrap() = Some(SnapshotCache {
        xml_path: snapshot_path.to_string_lossy().to_string(),
        entries: mapping.to_vec(),
    });
    logger
        .info("replace", format!("同步存档快照完成：{total} 条映射（直填，未重解析），耗时 {:.1?}", t_sync.elapsed()));
}

/// 快照预览取全量条目（uid + 头像相对路径）。imagePath 留空：文件探测按页做，
/// 前端对当前页调 query_snapshot_images 批量解析（整表几万条逐一探测文件开销太大）。
#[tauri::command]
pub fn query_snapshot(state: State<'_, AppState>, xml_path: String) -> Result<Vec<SnapshotEntry>, String> {
    let mut cache = state.snapshot_cache.lock().unwrap();
    // 正常流程「读取快照」已填好缓存且路径一致；路径不符（缓存被换走）时按请求路径重读兜底。
    let hit = cache.as_ref().map(|c| c.xml_path == xml_path).unwrap_or(false);
    if !hit {
        let path = PathBuf::from(&xml_path);
        if !path.is_file() {
            return Ok(Vec::new());
        }
        *cache = Some(SnapshotCache {
            xml_path: xml_path.clone(),
            entries: xml_parser::parse_xml_entries(&path)?,
        });
    }
    Ok(xml_parser::snapshot_entries(&cache.as_ref().unwrap().entries))
}

/// 按前端当前页批量解析快照头像的实际图片路径（与入参顺序一一对应；找不到为 null）。纯路径探测，不碰缓存。
#[tauri::command]
pub fn query_snapshot_images(img_dir: String, rel_paths: Vec<String>) -> Vec<Option<String>> {
    let root = Path::new(&img_dir);
    rel_paths.iter().map(|p| xml_parser::resolve_avatar_path(root, p)).collect()
}

/// 打开传入 XML 所在目录（「打开文件」按钮，两行 config.xml 共用）；路径由前端传该行路径（浏览态自洽）。
#[tauri::command]
pub fn open_snapshot_dir(path: String) -> Result<(), String> {
    let xml = PathBuf::from(path);
    if !xml.is_file() {
        return Err("存档 XML 快照尚未生成（请先执行一次替换）".into());
    }
    let dir = xml.parent().ok_or_else(|| "无法定位快照目录".to_string())?;
    explorer_open(dir, "存档快照目录")
}

/// 用Windows资源管理器打开目录。组 key 经 norm_dir 带尾部分隔符，而 explorer 对引号内的尾反斜杠解析脆弱
/// （含空格的路径会打不开正确位置），故传入前先去掉尾部分隔符。
fn explorer_open(dir: &Path, what: &str) -> Result<(), String> {
    let s = dir.to_string_lossy();
    let trimmed = s.trim_end_matches(['\\', '/']);
    // 盘根（`C:\`）去尾后是 `C:`（表示「该盘当前目录」而非根），需保留原样；裸分隔符同理。
    let target = if trimmed.is_empty() || trimmed.ends_with(':') {
        s.as_ref()
    } else {
        trimmed
    };
    std::process::Command::new("explorer").arg(target).spawn().map_err(|e| format!("打开{what}失败: {e}"))?;
    Ok(())
}

/// 打开标准规则目录（data/rules/）供用户编辑；缺失时先导出内置默认。
/// 编辑保存后下次替换/检查完整性即生效。
#[tauri::command]
pub fn open_rules_dir(state: State<'_, AppState>) -> Result<(), String> {
    templates::ensure_user_files(&state.data_dir)?;
    let dir = state.data_dir.join("rules");
    explorer_open(&dir, "规则目录")
}

/// 按 name 查规则文件登记表（唯一白名单来源 templates::rule_files()）。
/// 不在此 match：登记表由各标准模块提供「路径 + 校验 + 写回」，命令层只查表转发，新增标准无需改本文件。
fn rule_file(name: &str) -> Result<&'static templates::RuleFile, String> {
    // 表首次调用时构造一次并常驻。
    static TABLE: std::sync::LazyLock<Vec<templates::RuleFile>> = std::sync::LazyLock::new(templates::rule_files);
    TABLE.iter().find(|f| f.name == name).ok_or_else(|| format!("未知规则文件: {name}"))
}

/// 读取标准规则文件内容（供规则编辑对话框；缺失时先导出内置默认）。
#[tauri::command]
pub fn read_rule_file(state: State<'_, AppState>, name: String) -> Result<String, String> {
    let rf = rule_file(&name)?;
    let path = (rf.path)(&state.data_dir);
    if !path.is_file() {
        templates::ensure_user_files(&state.data_dir)?;
    }
    std::fs::read_to_string(&path).map_err(|e| format!("读取规则文件失败: {e}"))
}

/// 保存标准规则文件：先按该标准结构解析校验，合法才原子写回（json_store 会 pretty 格式化）。
#[tauri::command]
pub fn save_rule_file(state: State<'_, AppState>, name: String, content: String) -> Result<(), String> {
    let rf = rule_file(&name)?;
    let path = (rf.path)(&state.data_dir);
    (rf.save)(&path, &content)?;
    state.logger.info("rules", format!("已保存标准规则：{name}"));
    Ok(())
}

/// 读取国籍对照表（编辑器数据源）：入口先重读盘，手改 data/nationalities.json 后打开编辑器即见。
/// 读不出来（json 损坏）只记警告并返回当前生效表（启动时已回退默认），不阻断打开编辑器修复。
/// 【注意】此时编辑器看到的是生效表而非磁盘内容，点保存会覆盖损坏文件；原文已由
/// json_store::load 备份为 `nationalities.json.corrupt`，可据此找回。
#[tauri::command]
pub fn get_nationalities(state: State<'_, AppState>) -> NationalityDoc {
    match nationality::refresh(&state.data_dir) {
        Ok(table) => table.doc(),
        Err(e) => {
            state.logger.warn(
                "nationality",
                format!("读取国籍对照表失败，编辑器显示当前生效表：{e}"),
            );
            nationality::current().doc()
        }
    }
}

/// 保存国籍对照表：校验（码格式 / 语言归属 / 同语言全称唯一 / 至少一条）→ 原子写盘 →
/// 换成进程内当前表，下一次扫描、替换、提示词预览即用新映射，无需重启。
/// 校验或写盘失败时原文件保持不变，错误文案由前端直接弹窗展示。
/// 【不重算既有产物】刻意不刷 `rtf_cache`、不回写 config.xml：重解析上万行会让保存卡住，
/// 也不该悄悄改写已生成的映射。改表后需重新「扫描RTF」/「替换头像」才见新口径。
#[tauri::command]
pub fn save_nationalities(
    state: State<'_, AppState>,
    doc: NationalityDoc,
) -> Result<NationalityDoc, String> {
    let table = nationality::save_doc(&state.data_dir, doc)?;
    let saved = table.doc();
    let (codes, mappings) = (table.code_count(), table.mapping_count());
    nationality::install(Arc::new(table));
    state.logger.info(
        "nationality",
        format!("国籍对照表已保存：{codes} 个国籍码、{mappings} 条映射"),
    );
    Ok(saved)
}

/// 读取预览图片字节：WebView 无权读本地磁盘，故由 Rust 读出并以二进制响应（ArrayBuffer）返回，前端转 blob URL 显示。
#[tauri::command]
pub fn read_image(path: String) -> Result<tauri::ipc::Response, String> {
    let bytes = std::fs::read(&path).map_err(|e| format!("读取图片失败: {e}"))?;
    Ok(tauri::ipc::Response::new(bytes))
}

/// 分页查询日志（前端打开日志面板、或切换过滤条件时调）。
#[tauri::command]
pub fn query_logs(state: State<'_, AppState>, level: String, only: bool, offset: usize, limit: usize) -> LogPage {
    state.logger.query(&level, only, offset, limit)
}

// ===================== ⑦ AI 文生图 ===================================================================================

#[tauri::command]
pub fn get_image_ai_state(state: State<'_, AppState>) -> Result<Config, String> {
    // public_view：抹掉 Key 密文——前端只认 keysSet 布尔，不需要也不该拿到密文。
    Ok(state.image.lock().unwrap().public_view())
}

/// 保存生图设置（当前承载生成图保存位置：模式 + 自定义目录）。
/// 自定义目录 trim 后落盘；空串表示「另存到别处」仍用头像包内 `_generated`。
/// 与 `save_provider` 共用 `image_ai.json` 写入路径（原子写 + 返回抹掉 Key 密文的全量配置）。
#[tauri::command]
pub fn save_image_settings(
    state: State<'_, AppState>,
    mut settings: image_ai::GenSettings,
) -> Result<Config, String> {
    settings.custom_save_dir = settings.custom_save_dir.trim().to_string();
    let mut cfg = state.image.lock().unwrap();
    cfg.settings = settings;
    cfg.save_providers(&state.data_dir)?;
    Ok(cfg.public_view())
}

/// 渲染 `{{变量|默认值}}` 模板文本（无数据源时全取默认值）；`missing` 非空表示存在既无默认值又无数据源的占位符。
/// 入参用文本而非模板 ID：选中模板渲染一次、生成前对用户编辑后的文本再渲染一次，避免手工编辑被模板原文覆盖。
#[tauri::command]
pub fn render_prompt(body: String, vars: Option<HashMap<String, String>>) -> Result<image_ai::RenderOutcome, String> {
    Ok(image_ai::render(&body, &vars.unwrap_or_default()))
}

/// 按球员数据源渲染模板：uid 定位 rtf_cache 里的球员 → build_vars → render 模板 body。
/// 两把锁各自「锁内只做查找/clone」即释放，锁后都是纯内存计算。
#[tauri::command]
pub fn preview_prompt(
    state: State<'_, AppState>,
    uid: String,
    template_id: String,
) -> Result<image_ai::RenderOutcome, String> {
    let rec = {
        let cache = state.rtf_cache.lock().unwrap();
        cache.iter().find(|p| p.uid == uid).cloned()
    };
    let rec = rec.ok_or_else(|| format!("名单中没有该球员（{uid}），请先扫描RTF名单后再预览提示词"))?;
    let cfg = state.image.lock().unwrap().clone();
    let tpl = cfg
        .templates
        .iter()
        .find(|t| t.id == template_id)
        .ok_or_else(|| format!("找不到提示词模板（{template_id}）"))?;
    // 发色挑码以当前生效的标准四 CodeDomains.HairColor 为准（与存图目录第四段的校验同一码域）。
    let hair_color_axis = RuleConfig::load(&state.data_dir)
        .unwrap_or_else(|_| RuleConfig::builtin())
        .standard4
        .code_domains
        .hair_color;
    let (vars, hair_color_code) =
        image_ai::build_vars_with_hair_color_axis(&rec, tpl, hair_color_axis);
    let mut outcome = image_ai::render(&tpl.body, &vars);
    // 发色未知时随机挑中的发色码随渲染结果回传：前端随生成请求带到后端 → 存入画廊记录 →
    // 保存并替换/收尾自动替换按同一个码算 `_generated/<四码>` 目录，不另挑一次。
    outcome.hair_color_code = hair_color_code;
    Ok(outcome)
}

#[tauri::command]
pub fn save_provider(state: State<'_, AppState>, provider: image_ai::ProviderConfig) -> Result<Config, String> {
    let mut cfg = state.image.lock().unwrap();
    image_ai::upsert_provider(&mut cfg, provider)?;
    cfg.save_providers(&state.data_dir)?;
    Ok(cfg.public_view())
}

#[tauri::command]
pub fn delete_provider(state: State<'_, AppState>, id: String) -> Result<Config, String> {
    let mut cfg = state.image.lock().unwrap();
    // 删除前摘显示名供日志；名字为空时只记 id。
    let label = match cfg.provider(&id) {
        Some(p) if !p.name.trim().is_empty() => format!("{}（{id}）", p.name),
        _ => id.clone(),
    };
    image_ai::remove_provider(&mut cfg, &id)?;
    cfg.save_providers(&state.data_dir)?;
    let view = cfg.public_view();
    drop(cfg);
    // 服务商已删，会话内存里那把 Key 也一并清掉（它随配置行的 apiKey 字段一起消失）。
    state.image_keys.lock().unwrap().remove(&id);
    state.logger.info("image_ai", format!("已删除服务商：{label}"));
    Ok(view)
}

/// 保存/清除某服务商的 Key：密文写进该服务商行的 `apiKey` 字段并落盘，明文只留在会话内存。
/// 【锁序】image → image_keys；两段各自「锁内只做一件事」即释放，不嵌套。
#[tauri::command]
pub fn set_provider_key(state: State<'_, AppState>, id: String, key: String) -> Result<(), String> {
    let cleared = key.trim().is_empty();
    let sealed = if cleared {
        None
    } else {
        Some(crate::image_ai::seal_key(&key)?)
    };
    {
        let mut cfg = state.image.lock().unwrap();
        let Some(provider) = cfg.providers.iter_mut().find(|p| p.id == id) else {
            return Err(format!("找不到服务商（{id}）"));
        };
        provider.api_key = sealed;
        cfg.save_providers(&state.data_dir)?;
    }
    {
        let mut keys = state.image_keys.lock().unwrap();
        if cleared {
            keys.remove(&id);
        } else {
            keys.insert(id.clone(), key);
        }
    }
    // 只记「设/清」这个动作，绝不记 Key 内容。
    state.logger.info(
        "image_ai",
        if cleared {
            format!("已清除服务商 Key：{id}")
        } else {
            format!("已保存服务商 Key（加密保存在本机）：{id}")
        },
    );
    Ok(())
}

/// 已配置 Key 的服务商 id 列表（前端重启后靠它认回哪些已配置；只回 id，绝不回密文）。
#[tauri::command]
pub fn get_provider_key_state(state: State<'_, AppState>) -> Vec<String> {
    let mut ids: Vec<String> = state.image_keys.lock().unwrap().keys().cloned().collect();
    ids.sort();
    ids
}

#[tauri::command]
pub fn save_prompt_template(state: State<'_, AppState>, template: image_ai::PromptTemplate) -> Result<Config, String> {
    let mut cfg = state.image.lock().unwrap();
    image_ai::upsert_template(&mut cfg, template)?;
    cfg.save_templates(&state.data_dir)?;
    Ok(cfg.public_view())
}

#[tauri::command]
pub fn delete_prompt_template(state: State<'_, AppState>, id: String) -> Result<Config, String> {
    let mut cfg = state.image.lock().unwrap();
    // 删除前摘显示名供日志；名字为空时只记 id。
    let label = match cfg.templates.iter().find(|t| t.id == id) {
        Some(t) if !t.name.trim().is_empty() => format!("{}（{id}）", t.name),
        _ => id.clone(),
    };
    image_ai::remove_template(&mut cfg, &id)?;
    cfg.save_templates(&state.data_dir)?;
    state.logger.info("image_ai", format!("已删除提示词模板：{label}"));
    Ok(cfg.public_view())
}

#[tauri::command]
pub async fn generate_image(
    state: State<'_, AppState>,
    req: image_ai::GenRequest,
) -> Result<image_ai::GenResult, image_ai::ImageGenError> {
    // await 前把配置 clone 出锁；image 锁即取即放，与 image_keys 保持全仓单一锁序（image → image_keys → queue），不嵌套持有。
    let cfg = state.image.lock().unwrap().clone();
    // 仅校验请求自身的完整性；厂商约束（尺寸/张数/提示词长度）由 provider 层解释，见 generate。
    image_ai::validate_complete(&cfg, &req)?;
    // 免 Key 协议（本地 ComfyUI）传空串占位，适配器不使用（见 ProviderKind::needs_key）。
    let needs_key = cfg.provider(&req.provider_id).map(|p| p.kind.needs_key()).unwrap_or(true);
    let key = if needs_key {
        state
            .image_keys
            .lock()
            .unwrap()
            .get(&req.provider_id)
            .cloned()
            .ok_or_else(|| image_ai::ImageGenError::not_configured("请先输入 API Key（加密保存在本机）"))?
    } else {
        String::new()
    };
    // 日志标签先摘出来：req 随后按值交给 generate，之后取不到。
    let provider = req.provider_id.clone();
    let model = req.model.clone();
    let label = match req.uid.as_deref().filter(|u| !u.is_empty()) {
        Some(uid) => format!("{uid}｜{provider}/{model}"),
        None => format!("{provider}/{model}"),
    };
    let started = Instant::now();
    // 提交前留痕：谁 + 这条要发的参数。队列那条链路在 gen_queue::run_entry 里同样打一行，
    // 两处格式一致，排查时按「提交生图 / 队列任务开始」直接筛。
    log::info!(
        target: "image_ai",
        "提交生图：{} | {}",
        image_ai::person_summary(&req),
        image_ai::request_summary(&req)
    );
    // 单张直发不展示阶段：空回调（阶段进度只有队列批处理会呈现在界面上）。
    // 单张没有取消入口，给一个永不复位的令牌即可（generate 只读它）。
    let no_cancel = image_ai::CancelToken::new();
    match image_ai::generate(&state.data_dir, &cfg, &key, req, &|_| {}, &no_cancel).await {
        Ok(result) => {
            state.logger.info(
                "image_ai",
                format!("生成完成：{label}，{} 张图，耗时 {:.1?}", result.images.len(), started.elapsed()),
            );
            Ok(result)
        }
        Err(mut e) => {
            // 厂商可能把 Key 抄回错误文案，日志与前端展示前统一抹掉。
            e.scrub(&key);
            state.logger.error("image_ai", format!("生成失败：{label}：{}", e.message));
            Err(e)
        }
    }
}

/// 读取持久画廊记录，并逐条现算图片是否仍在会话临时目录（存在性只在查询期计算，绝不写回 gallery.json）。
#[tauri::command]
pub fn get_gallery(state: State<'_, AppState>) -> Result<Vec<image_ai::GalleryItem>, String> {
    Ok(image_ai::load_gallery_items(&state.data_dir))
}

#[tauri::command]
pub fn save_generated_image(
    state: State<'_, AppState>,
    image_id: String,
    target_path: String,
) -> Result<String, String> {
    // 源文件按 file_stem 现找：生成图扩展名由服务商响应决定（可能 jpeg/webp），不能写死 .png
    // ——否则非 PNG 的图会一律报「源图片已失效」。
    let src = find_tmp_image(&image_ai::tmp_dir(&state.data_dir), &image_id)?;
    let src_ext = src
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("png")
        .to_ascii_lowercase();
    let mut target = PathBuf::from(&target_path);
    match target.extension().and_then(|s| s.to_str()) {
        // 用户没写扩展名：补上真实格式，落盘文件名才和内容一致
        None => {
            target.set_extension(&src_ext);
        }
        // 显式写了别的格式：另存只做字节复制、不转码，必须说清为什么不给写
        Some(ext) if !ext.eq_ignore_ascii_case(&src_ext) => {
            return Err(format!(
                "目标扩展名 .{ext} 与图片实际格式 .{src_ext} 不一致：另存不转码，请改用 .{src_ext} 后再保存"
            ));
        }
        Some(_) => {}
    }
    json_store::copy_atomic(&src, &target)?;
    // 保存落点（路径 + 文件名）回写画廊记录，让「另存为」也有可追溯的最终位置。
    // 失败只告警——文件已安全落盘，不能因记录写不进去就报保存失败。
    if let Err(e) = image_ai::record_saved_image(&state.data_dir, &image_id, &target) {
        state.logger.warn("image_ai", format!("保存落点写入画廊记录失败（{image_id}）: {e}"));
    }
    let target_str = target.to_string_lossy().to_string();
    state.logger.info("image_ai", format!("生成图另存：{target_str}"));
    Ok(target_str)
}

/// 在 `.imgtmp` 里按 image_id 找源文件。生成图扩展名由服务商响应决定，故按 file_stem 遍历比对（不写死 .png）。
/// 找不到＝图片已被会话清理或 id 传错。
fn find_tmp_image(tmp_dir: &Path, image_id: &str) -> Result<PathBuf, String> {
    let entries =
        std::fs::read_dir(tmp_dir).map_err(|e| format!("读取生成图临时目录失败（{}）: {e}", tmp_dir.display()))?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() && p.file_stem().and_then(|s| s.to_str()) == Some(image_id) {
            return Ok(p);
        }
    }
    Err(format!("生成图中不存在该图片（{image_id}）：可能已被会话清理，请重新生成后再保存并替换"))
}

/// 展开命名模板：`{uid}` → 球员 UID，`{index}` → 序号；其余内容（含未知占位符）按字面量原样保留。
/// 只认这两个占位符：未知的不猜、不报错，原样落进文件名，用户一眼能改掉。
fn expand_naming(pattern: &str, uid: &str, index: usize) -> String {
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut rest = pattern;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('}') {
            Some(close) => {
                match &after[..close] {
                    "uid" => out.push_str(uid),
                    "index" => out.push_str(&index.to_string()),
                    // 未知占位符（含配对花括号）按字面量回填
                    other => out.push_str(&format!("{{{other}}}")),
                }
                rest = &after[close + 1..];
            }
            // 没有配对的右括号：剩余内容全部原样
            None => {
                out.push_str(&rest[open..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// 统计目标目录里属于该 uid 的已有文件数（file_stem 以 `{uid}_` 开头）；只数文件，同名目录与读目录失败一律跳过。
fn count_existing(dir: &Path, uid: &str) -> usize {
    let prefix = format!("{uid}_");
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| {
                    let p = e.path();
                    p.is_file() && p.file_stem().and_then(|s| s.to_str()).is_some_and(|s| s.starts_with(&prefix))
                })
                .count()
        })
        .unwrap_or(0)
}

/// 抽图池以词干（去扩展名）为唯一身份：目标词干已被同目录任意图片扩展名占用都算撞名。
/// 只查 `.png` 会让已有 `.jpg/.jpeg` 与新写的 `.png` 共用一个词干（扫描时同名被折叠、互相遮蔽）。
fn stem_taken(dir: &Path, stem: &str) -> bool {
    ["png", "jpg", "jpeg"].iter().any(|ext| {
        dir.join(format!("{stem}.{ext}")).exists()
            || dir.join(format!("{stem}.{}", ext.to_ascii_uppercase())).exists()
    })
}

/// 计算落盘目标：index 从「同 uid 已有数 + 1」起步，目标名已存在则继续递增。
/// 不能指望 copy_atomic 拒绝覆盖（它是覆盖写）；模板不含 {index} 时递增也腾不出新名字，有限次后报错，而非静默覆盖旧图。
fn next_free_target(gen_dir: &Path, pattern: &str, uid: &str) -> Result<PathBuf, String> {
    let mut index = count_existing(gen_dir, uid) + 1;
    let mut stem = expand_naming(pattern, uid, index);
    let mut target = gen_dir.join(format!("{stem}.png"));
    let mut tries = 0;
    // 同名（含 .jpg/.jpeg 同词干、同名目录）都算占用，提前避让比覆盖/写失败好。
    while target.exists() || stem_taken(gen_dir, &stem) {
        if tries >= 32 {
            return Err(format!(
                "目标文件已存在且命名模板无法自动避让（{}）：请给命名模板加上 {{index}}",
                target.display()
            ));
        }
        index += 1;
        stem = expand_naming(pattern, uid, index);
        target = gen_dir.join(format!("{stem}.png"));
        tries += 1;
    }
    Ok(target)
}

/// 生成图在头像包内的顶层目录名。生成区必须与正式池在目录上分开：
/// 图一旦落进池目录就会被扫描收进抽图池，与原始素材再也分不出来。
/// 【常量定义在 facepack_scanner】判定层也要认这个名字（生成区不参与标准判定），
/// 两处各写一份迟早会漂移，所以只在那边定义、这里引用。

/// 多级池（config.xml 里 from 的目录部分，如 `WF/China`）逐段拼到 base 下；空池 = base 本身。
fn join_pool(base: &Path, pool: &str) -> PathBuf {
    let mut p = base.to_path_buf();
    for seg in pool.split('/').filter(|s| !s.is_empty()) {
        p = p.join(seg);
    }
    p
}

/// 池取自 config.xml 的 from，属于外部输入：逐段滤掉能越出包根的片段，其余原样保留。
/// 不做 FolderList 白名单——Unknown 布局的池键本就不在配置里。
fn sanitize_pool(raw: &str) -> String {
    raw.replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty() && *s != "." && *s != ".." && !s.starts_with('.') && !s.contains(':'))
        .collect::<Vec<_>>()
        .join("/")
}

/// 归一化用户可编辑的相对路径（相对 `_generated`）。无扩展名补 `.png`；
/// 非 png 扩展名直接拒——落盘内容恒为 png 字节，扩展名写错 FM 找不到图。
fn normalize_rel_target(raw: &str) -> Result<String, String> {
    let s = raw.trim().replace('\\', "/");
    let s = s.trim_matches('/');
    if s.is_empty() {
        return Err("保存路径不能为空".into());
    }
    let mut segs: Vec<String> = Vec::new();
    for seg in s.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!("保存路径含非法片段（{seg}）：不能使用 . 或 .."));
        }
        if seg.starts_with('.') {
            return Err(format!("保存路径的目录名不能以 . 开头（{seg}）"));
        }
        if seg.contains(':') {
            return Err("保存路径必须是相对路径（不能含盘符或冒号）".into());
        }
        segs.push(seg.to_string());
    }
    if segs[0] == GENERATED_DIR {
        return Err(format!("路径直接写在 {GENERATED_DIR} 之后即可，不要重复包含该目录"));
    }
    let last = segs.len() - 1;
    let stem = Path::new(&segs[last]).file_stem().and_then(|s| s.to_str()).unwrap_or("");
    if stem.is_empty() {
        return Err("保存路径缺少文件名".into());
    }
    let ext = Path::new(&segs[last]).extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        // 扩展名统一小写：FM 在大小写敏感的文件系统上按 from 原样找文件。
        Some("png") => segs[last] = Path::new(&segs[last]).with_extension("png").to_string_lossy().to_string(),
        Some(other) => return Err(format!("生成图统一保存为 .png，不能使用 .{other}")),
        None => segs[last].push_str(".png"),
    }
    Ok(segs.join("/"))
}

/// 用户指定的文件名已存在时静默递增（`name_1.png`、`name_2.png`…），绝不覆盖旧图。
/// 占用判定用 exists（同名目录也算），并同时避开同词干的 `.jpg/.jpeg`（抽图池按词干识别）。
/// 上限与命名模板避让同口径：撞满 32 个说明命名本身有问题，报错让用户改。
fn unique_target(dir: &Path, stem: &str) -> Result<PathBuf, String> {
    let first = dir.join(format!("{stem}.png"));
    if !first.exists() && !stem_taken(dir, stem) {
        return Ok(first);
    }
    for n in 1..=32 {
        let cand = format!("{stem}_{n}");
        let p = dir.join(format!("{cand}.png"));
        if !p.exists() && !stem_taken(dir, &cand) {
            return Ok(p);
        }
    }
    Err(format!("同名文件过多，无法自动避让：{stem}.png（{}）", dir.display()))
}

/// 规划落点：`base` 是当前保存位置设置的基目录，返回「绝对路径 + 相对 base 的展示路径」。
/// 未给相对路径（弹窗默认值）时按「池 + 命名模板」生成；给了就按用户的走（同名静默递增）。
/// 预览命令与保存命令共用这一份规划，弹窗里看到的位置就是实际写下去的位置。
fn plan_save_target(
    base: &Path,
    pool: &str,
    pattern: &str,
    uid: &str,
    user_rel: Option<&str>,
) -> Result<(PathBuf, String), String> {
    match user_rel.map(str::trim).filter(|r| !r.is_empty()) {
        Some(raw) => {
            let rel = normalize_rel_target(raw)?;
            let p = Path::new(&rel);
            // Path::new("a.png").parent() 是空路径，join("") 会带出尾分隔符并让 file_name 失效，故显式过滤。
            let parent = p.parent().filter(|d| !d.as_os_str().is_empty());
            let dir = parent.map(|d| base.join(d)).unwrap_or_else(|| base.to_path_buf());
            let stem = p.file_stem().and_then(|s| s.to_str()).ok_or("保存路径缺少文件名")?;
            let target = unique_target(&dir, stem)?;
            let name = target.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            let shown = match parent {
                Some(d) => format!("{}/{}", d.to_string_lossy().replace('\\', "/"), name),
                None => name.to_string(),
            };
            Ok((target, shown))
        }
        None => {
            let dir = join_pool(base, pool);
            let target = next_free_target(&dir, pattern, uid)?;
            let name = target.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            let shown = if pool.is_empty() { name.to_string() } else { format!("{pool}/{name}") };
            Ok((target, shown))
        }
    }
}

/// 存图落点的基目录 + 池子目录：单张「保存并替换」、批量收尾自动替换与落点预览共用这一份口径。
/// - `Formal`：标准四包且四码齐全 → `(<包>, <四码>)`；标准四但四码不全 → `(<包>/_generated, "")`
///   （不写包根、不造非法码目录）；非标准四包 → 回落 `(<包>/_generated, <池>)`。
/// - `Generated`（默认）：`custom_save_dir` 非空 → `(<自定义目录>, <池>)`；否则
///   `(<包>/_generated, <池>)`（与既有行为逐字一致）。
fn resolve_save_base(
    img_dir: &Path,
    settings: &image_ai::GenSettings,
    std4_pack: bool,
    four_code: Option<&str>,
    fallback_pool: &str,
) -> (PathBuf, String) {
    if settings.save_mode == image_ai::SaveMode::Formal {
        if std4_pack {
            return match four_code.filter(|d| !d.is_empty()) {
                Some(dir) => (img_dir.to_path_buf(), dir.to_string()),
                None => (img_dir.join(GENERATED_DIR), String::new()),
            };
        }
        return (img_dir.join(GENERATED_DIR), fallback_pool.to_string());
    }
    let custom = settings.custom_save_dir.trim();
    let base = if custom.is_empty() {
        img_dir.join(GENERATED_DIR)
    } else {
        PathBuf::from(custom)
    };
    (base, fallback_pool.to_string())
}

/// 在「国籍同名目录 → 种族目录」里取第一个包内真实存在的一级目录（与标准二的候选顺序一致）。
/// 都不存在返回空串：宁可落 `_generated/` 根，也不凭空造一个池目录。
fn pick_existing_pool(img_dir: &Path, primary_nat: &str, eth: &str) -> String {
    for cand in [primary_nat, eth] {
        let pool = sanitize_pool(cand);
        if !pool.is_empty() && img_dir.join(&pool).is_dir() {
            return pool;
        }
    }
    String::new()
}

/// 标准四四码目录（`种族码/肤色码/发长码/发色码`）：与抽图同一取码口径。
/// 发色未知时用 `hair_color`（本次生成已记录的随机码）拼第四段；码不全/记录缺失返回 None。
fn std4_code_dir_for(
    state: &State<'_, AppState>,
    uid: &str,
    hair_color: Option<u8>,
) -> Option<String> {
    let rec = {
        let variants = xml_parser::with_newgen_prefix_variants(uid);
        let cache = state.rtf_cache.lock().unwrap();
        cache.iter().find(|p| variants.contains(&p.uid)).cloned()
    }?;
    let cfg = RuleConfig::load(&state.data_dir).ok()?;
    templates::standard4::code_dir_with_hair_color(&rec, &cfg.standard4.code_domains, hair_color)
}

/// 无映射球员的默认池：按名单里的国籍，经标准二的族裔规则（ethnics + code_rules）推出目录。
/// 【为何复用标准二】它就是「名单国籍 → 头像包目录」的既有唯一口径；另写一套会让生成落点与
/// 抽图归属分叉。只影响图放哪个子目录——from 由落点反推，不会写错映射。
/// 【标准四包另走四码】`std4_pack` 为真时落点改按 `种族码/肤色码/发长码/发色码`（与抽图规则同一函数
/// `standard4::code_dir_with_hair_color`）；四码不全就落 `_generated` 根 —— 不把标准二的族裔目录名
/// 塞进一个四码分层的包（那会造出包内根本没有的目录，图再也对不上任何码位）。
/// `hair_color` 是本次生成已定下的发色码（名单发色未知时是提示词渲染随机挑中的那个）：
/// 传入后提示词与目录共用同一个值，不会在落点阶段再随机一次。
fn derive_pool(
    state: &State<'_, AppState>,
    img_dir: &str,
    uid: &str,
    std4_pack: bool,
    hair_color: Option<u8>,
) -> String {
    let variants = xml_parser::with_newgen_prefix_variants(uid);
    let rec = {
        let cache = state.rtf_cache.lock().unwrap();
        cache.iter().find(|p| variants.contains(&p.uid)).cloned()
    };
    let Ok(cfg) = RuleConfig::load(&state.data_dir) else { return String::new() };
    derive_pool_with(rec.as_ref(), img_dir, std4_pack, hair_color, &cfg)
}

/// `derive_pool` 的纯函数核心（去掉 State 依赖，便于单测覆盖标准四分支出）。
/// 标准四：四码齐全 → 四码目录；缺码/记录缺失 → 空串（落 `_generated` 根）。
/// 非标准四：按标准二族裔规则推出包内真实存在的目录。
fn derive_pool_with(
    rec: Option<&PlayerRecord>,
    img_dir: &str,
    std4_pack: bool,
    hair_color: Option<u8>,
    cfg: &RuleConfig,
) -> String {
    if std4_pack {
        return rec
            .and_then(|r| {
                templates::standard4::code_dir_with_hair_color(
                    r,
                    &cfg.standard4.code_domains,
                    hair_color,
                )
            })
            .unwrap_or_default();
    }
    let Some(rec) = rec else { return String::new() };
    let s2 = &cfg.standard2;
    let Some(e1) = s2.ethnics.get(&rec.primary_nat) else { return String::new() };
    let e2 = if rec.sec_nat.is_empty() {
        None
    } else {
        s2.ethnics.get(&rec.sec_nat).map(String::as_str)
    };
    let eth = templates::standard2::apply_code_rule(&rec.ethnicity_code, e1, e2, &s2.code_rules);
    pick_existing_pool(Path::new(img_dir), &rec.primary_nat, &eth)
}

/// 球员所属池 = 映射行 from 的目录部分（config.xml 口径）。
/// 取数顺序：最近一次替换的映射缓存 → 本档本组快照 → 当前头像包的 live config.xml → 按国籍推导。
/// 前三级都查不到（球员在这个包里本来就没有脸）才推导；全落空则返回空串，落 `_generated/` 根。
/// `std4_pack`：当前包是否标准四（四码分层），只影响「推导」这一级的落点形态（见 `derive_pool`）。
/// `hair_color`：本次生成已定下的发色码（标准四推导落点用，见 `derive_pool`）。
fn resolve_pool(
    state: &State<'_, AppState>,
    uid: &str,
    std4_pack: bool,
    hair_color: Option<u8>,
) -> String {
    // 【标准四只认四码现算】不拿 config.xml 里的 from 当池：生成图保存后 from 是
    // `_generated/3/12/2/7` 或 `3/12/2/7`，再拼 base 会叠出重复目录；发色未知时还必须用
    // 本次生成记录的随机码（hair_color），不能靠历史映射。码不全返回空串（落基目录根）。
    if std4_pack {
        return std4_code_dir_for(state, uid, hair_color).unwrap_or_default();
    }
    let variants = xml_parser::with_newgen_prefix_variants(uid);
    let mut mapping = {
        let cache = state.mapping_cache.lock().unwrap();
        cache.iter().find(|m| variants.contains(&m.uid)).cloned()
    };
    let (cur_group, snap) = {
        let pm = state.pm.lock().unwrap();
        let g = pm.cur_group.clone();
        let snap = g
            .as_ref()
            .map(|g| crate::paths::group_xml_path(&pm.user_cfg_path(), &pm.cur_prf, g));
        (g, snap)
    };
    if mapping.is_none() {
        if let Some(snap) = snap {
            let snap_str = snap.to_string_lossy().to_string();
            mapping = {
                let cache = state.snapshot_cache.lock().unwrap();
                cache
                    .as_ref()
                    .filter(|c| c.xml_path == snap_str)
                    .and_then(|c| c.entries.iter().find(|e| variants.contains(&e.uid)).cloned())
            };
            if mapping.is_none() && snap.is_file() {
                if let Ok(xml) = xml_parser::parse_xml(&snap) {
                    mapping = variants.iter().find_map(|u| xml.get(u).cloned());
                }
            }
        }
    }
    // 【兜底读 live config.xml】前两级只在「本档在这个包上跑过替换」时才有内容；用户只是生图再保存时
    // 两级都是空的，但球员在包里本来就有归属目录——「所属池」问的是它，不是「本档上次抽到了哪个池」。
    // 只影响图落在哪个子目录：映射仍由替换链路按本档快照重写，不会把别档的 from 带进来。
    if mapping.is_none() {
        if let Some(g) = cur_group.as_deref() {
            if let Ok(xml) = xml_parser::parse_xml(&Path::new(g).join("config.xml")) {
                mapping = variants.iter().find_map(|u| xml.get(u).cloned());
            }
        }
    }
    if mapping.is_none() {
        if let Some(g) = cur_group.as_deref() {
            return derive_pool(state, g, uid, std4_pack, hair_color);
        }
    }
    mapping.map(|m| sanitize_pool(&m.ethnicity)).unwrap_or_default()
}

/// 当前头像包是否按标准四（四码分层）组织。只影响「AI 存图默认落点」要不要按四码分层，
/// 与抽图归属无关（抽图由 `templates::for_layout` 按同一个目录口径判定）。
/// 【先缓存、再浅层探测】缓存命中（本次会话扫过该包）直接 classify，零磁盘开销；未命中走
/// 「检查完整性」的浅层遍历 —— 它按各标准口径下沉（标准三 3 段、标准四四层码目录 + 一层），
/// 足以判定归属，比全量扫盘便宜一个数量级。
/// 【不要放进逐人循环】一次批量保存/预览只该调一次（见 run_auto_replace_batch）。
fn pack_is_standard4(state: &State<'_, AppState>, img_dir: &str) -> bool {
    let Ok(cfg) = RuleConfig::load(&state.data_dir) else { return false };
    let cached = {
        let guard = state.faces_cache.lock().unwrap();
        guard
            .as_ref()
            .filter(|c| c.img_dir == img_dir)
            .map(|c| c.scan.clone())
    };
    pack_is_standard4_with(img_dir, &cfg, cached.as_deref())
}

/// `pack_is_standard4` 的纯函数核心（去掉 State 依赖，便于单测覆盖标准四/Unknown 分支）。
fn pack_is_standard4_with(img_dir: &str, cfg: &RuleConfig, cached: Option<&PackScan>) -> bool {
    match cached {
        Some(scan) => facepack_scanner::classify_scan(scan, &cfg.dir_specs()).standard() == 4,
        None => {
            facepack_scanner::check_integrity_progress(img_dir, &cfg.dir_specs(), &mut |_, _| {})
                .standard
                == 4
        }
    }
}

/// 「保存并替换」的回执。`replaced=false` = 图片已落进目标目录，但该 UID 在当前档的
/// config.xml 里没有映射行（或落点在头像包外），替换链路没改动任何东西 —— 前端据此提示「未替换」，
/// 不能报成功。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveReplaceResult {
    pub image: image_ai::GenImage,
    pub replaced: bool,
}

/// 「保存并替换」：把 .imgtmp 里的生成图落盘到保存位置设置指定的目录（默认
/// `<当前组>/_generated/<池>/`；正式四段目录 / 自定义目录见 `resolve_save_base`），再复用单人换脸链
/// （互斥检查/快照归位/改 config.xml/缓存同步）；映射表没有该 UID 时追加一条（insert_missing）。
/// `rel_target` 是弹窗里确认过的相对路径（相对当前模式的基目录）；None/空 → 按球员所属池自动生成。
/// 【为什么是同步 fn】内部无 await 点。注意 Tauri 同步命令跑在主线程：这里只承接「单张手动保存」，
/// 批量场景不走它——收尾替换由 auto_replace_batch_inner 一轮写完（见其注释）。
#[tauri::command]
pub fn save_and_replace(
    state: State<'_, AppState>,
    image_id: String,
    uid: String,
    rel_target: Option<String>,
    save_backup: bool,
    // 点击「保存并替换」时弹窗里显示的作用域（档 + 组）。写锁内比对，不一致就整单拒绝：
    // 前端静置时切档/切组不会被写锁挡住，只有把期望值带进来才拦得住「看着 A 写进 B」。
    expect_profile: Option<String>,
    expect_group: Option<String>,
) -> Result<SaveReplaceResult, String> {
    let uid = uid.trim().to_string();
    // ① 统一写锁：保存链路包含「复制图片 → 改 config.xml → 同步快照」，必须整段持锁；
    //    只做检查不占锁，检查与写之间仍会被自动替换插进来（原实现的窗口）。
    let Some(_write_guard) = RunningGuard::acquire(&state.running) else {
        state.logger.warn("image_ai", "保存并替换被拒绝：其他写档任务正在进行");
        return Err(BUSY_WRITING.into());
    };
    // ①.5 作用域校验（写锁内读当前档/组）：与弹窗确认时看到的那一份必须一致
    ensure_write_scope(&state, expect_profile.as_deref(), expect_group.as_deref())?;
    // ② 短锁取生效配置（命名模板 + 保存位置设置；clone 后即放锁，锁内不做任何重活）。
    let (pattern, settings) = {
        let cfg = state.image.lock().unwrap();
        (cfg.settings.naming_pattern.clone(), cfg.settings.clone())
    };
    // ③ 源文件：.imgtmp 按 image_id 找（扩展名不写死，见 find_tmp_image）。
    let src = find_tmp_image(&image_ai::tmp_dir(&state.data_dir), &image_id)?;
    // ④ 当前组目录：生成图必须落进头像包（或保存位置设置指定的自定义目录），替换链路才能按
    //    「包内图片」解析（parse_image_path_in_pack 会 canonicalize 后剥离组目录前缀，包外路径会被拒）。
    let img_dir = {
        let pm = state.pm.lock().unwrap();
        pm.cur_group.clone().ok_or("请先关联头像包（当前没有选中组），再保存并替换")?
    };
    // ⑤ 落点：由保存位置设置统一决定（默认 `_generated/<池>`；正式四段目录写进抽图池；
    //    自定义目录写所选目录）。用户弹窗里改过的相对路径优先，基目录仍按同一设置来。
    let std4_pack = pack_is_standard4(&state, &img_dir);
    // 本次生成定下的发色码（发色未知时提示词渲染挑的那个）：按图 id 从画廊记录回查，
    // 与落点预览同一来源，保证实际落盘目录与提示词发色一致。
    let hair = image_ai::hair_color_code_for(&state.data_dir, &image_id);
    let four_code = std4_pack.then(|| std4_code_dir_for(&state, &uid, hair)).flatten();
    let fallback_pool = if std4_pack {
        // 标准四只走四码现算（不拿历史映射当池）；码不全时为空串（落基目录根）。
        four_code.clone().unwrap_or_default()
    } else {
        resolve_pool(&state, &uid, false, hair)
    };
    let (base, pool) = resolve_save_base(
        Path::new(&img_dir),
        &settings,
        std4_pack,
        four_code.as_deref(),
        &fallback_pool,
    );
    let (target, _) = plan_save_target(&base, &pool, &pattern, &uid, rel_target.as_deref())?;
    let target_dir = target.parent().unwrap_or(base.as_path());
    std::fs::create_dir_all(target_dir)
        .map_err(|e| format!("创建生成图目录失败（{}）: {e}", target_dir.display()))?;
    json_store::copy_atomic(&src, &target)?;
    // ⑤.5 保存落点回写画廊记录（路径 + 文件名）。失败只告警，不阻断保存/替换。
    if let Err(e) = image_ai::record_saved_image(&state.data_dir, &image_id, &target) {
        state.logger.warn("image_ai", format!("保存落点写入画廊记录失败（{image_id}）: {e}"));
    }
    // ⑥ 复用单人换脸全链：互斥/快照归位/改 config.xml/同步 mapping_cache 与存档快照全部继承。
    //    命中与否必须上报：图片已安全落盘，但没命中＝映射一行都没改，报「成功」会让用户
    //    以为换上了，回头在名单/快照预览里找不到新头像（replaced=false 由前端换成警告文案）。
    let target_str = target.to_string_lossy().to_string();
    let logger = state.logger.clone();
    // 落点在头像包外（例如自定义保存目录）：文件已安全落盘，但映射只能指向包内文件，
    // 因此跳过单人换脸链并按 replaced=false 回报，不把「没写映射」伪装成成功。
    let in_pack = xml_parser::parse_image_path_in_pack(&img_dir, &target_str).is_some();
    // 生成图允许「当前包还没有这名球员的映射」：insert_missing=true 时追加一行。
    let replaced = if in_pack {
        replace_single_face_impl(&state, uid.clone(), target_str.clone(), save_backup, true)?
    } else {
        logger.warn("image_ai", format!("保存并替换未写映射：落点不在头像包内（{target_str}）"));
        false
    };
    let bytes = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
    if replaced {
        logger.info("image_ai", format!("保存并替换完成：{uid} → {target_str}（{bytes} 字节）"));
    } else {
        logger.warn("image_ai", format!("图片已保存但未能写入映射（config.xml 缺失或结构异常，或落点在头像包外）：{uid}（{target_str}）"));
    }
    Ok(SaveReplaceResult {
        image: image_ai::GenImage {
            id: image_id,
            path: target_str,
            bytes,
        },
        replaced,
    })
}

// ===================== 「全自动」批次的收尾自动替换（批次级写盘） ================================================

/// 收尾自动替换的事件名（前端 listen("gen:queue:autoreplace")）。
/// 与 gen:queue:finished 分开推：替换在 finished 之后才执行（一轮落盘 + 一轮写表），结果独立汇总。
pub const GEN_QUEUE_AUTOREPLACE_EVENT: &str = "gen:queue:autoreplace";

/// 收尾自动替换开始写盘的事件名：前端据此进入「正在写入 config.xml」态并禁用切档/保存。
/// 结束一定伴随 GEN_QUEUE_AUTOREPLACE_EVENT（即使 0 条可写也会发，防止前端一直停在写入态）。
pub const GEN_QUEUE_AUTOREPLACE_START_EVENT: &str = "gen:queue:autoreplace:start";

/// 前端未提供批次 id 时的兜底序号（正常流程由前端生成并随 start_queue 传入，见 queueStart）。
static AUTO_REPLACE_BATCH_SEQ: AtomicU64 = AtomicU64::new(1);

/// 「收尾替换开始」事件载荷：batchId 用于前端丢弃上一批迟到的事件。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct AutoReplaceStartPayload {
    batch_id: String,
}

/// 「收尾替换汇总」事件载荷：batchId（前端按它过滤旧批）+ 独立成块的 summary。
/// 【为什么不用 flatten】平铺时汇总字段一增一减都会自动流进事件契约，前端只能跟着漂；
/// 分层后事件形状固定为 `{ batchId, summary }`，summary 自身的演化与事件协议解耦。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct AutoReplaceEventPayload {
    batch_id: String,
    summary: AutoReplaceSummary,
}

/// 批次自动替换的收尾汇总（gen:queue:autoreplace 载荷；camelCase 对齐前端 types.ts）。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoReplaceSummary {
    /// 本批成功出图、参与自动替换的条目数
    pub total: u32,
    /// 映射已写入 config.xml 的条数（命中改写或追加）
    pub applied: u32,
    /// 图片已落盘但映射未写入（config.xml 缺失/无法追加/整轮改写失败）
    pub missed: u32,
    /// 图片落盘阶段就失败的条数（临时图不存在、复制失败等）
    pub failed: u32,
}

/// 批次启动时固化的替换作用域：收尾替换只写这份档/组的文件，运行中切档/切组不影响本批
/// （队列条目本就绑定入队时的工作区；这也是把替换从前端逐张 IPC 挪到后端的原因之一——
/// 前端只能读「当前」作用域，收尾积压时读到谁全看运气）。
/// `save_settings` 同样在启动时固化：批量生成期间改保存位置不会让同一批的落点前后不一致。
struct AutoReplaceScope {
    img_dir: String,
    snap: PathBuf,
    save_backup: bool,
    save_settings: image_ai::GenSettings,
}

/// 本批里「成功出图」的条目：返回 (uid, 第一张图 id, 本次生成定下的发色码)，按 batch_ids 顺序。
/// 失败/取消条目不替换；成功条目取第一张图（config.xml 一人一行，n>1 的其余图留画廊）。
/// `hair_color_code` 取条目请求里随提示词渲染带下来的值：发色未知时提示词与落盘目录共用它，
/// 收尾替换不会另挑一次颜色。
/// 【同一球员在本批出现多次 → 只留一条】队列是人手动勾出来的，同一 UID 可能被入队两次。
/// 若照样逐条落盘，两张图会各占一个文件名，而映射只有一行（后写者胜）——先落的那张就没有
/// 任何映射指向它，永远留在 `_generated/` 里成为孤儿。这里按最后一次的出图合成一条并留痕。
/// 【收尾替换的唯一圈定口径】正常写表与「撞车让路」两条路径都从这里取数：
/// 汇总的 total 才在两边都是「本批成功出图、参与替换的条目数」，不会一条路按成功数、
/// 另一条路按排队数。上一轮遗留的成功条目不在 batch_ids 里，不会被重写。
fn successful_batch_images(
    queue: &Mutex<gen_queue::QueueState>,
    batch_ids: &[String],
    logger: &impl LogSink,
) -> Vec<(String, String, Option<u8>)> {
    let (out, dup) = {
        let q = queue.lock().unwrap();
        let mut out: Vec<(String, String, Option<u8>)> = Vec::with_capacity(batch_ids.len());
        // uid → out 中的下标（借用 q，故只在锁作用域内存在）
        let mut seen: HashMap<&str, usize> = HashMap::with_capacity(batch_ids.len());
        let mut dup = 0usize;
        for id in batch_ids {
            let Some(e) = q.entries.iter().find(|e| e.id == *id) else { continue };
            if e.status != gen_queue::QueueStatus::Success || e.images.is_empty() {
                continue;
            }
            let image = e.images[0].id.clone();
            let hair = e.req.hair_color_code;
            match seen.get(e.uid.as_str()) {
                Some(&i) => {
                    // 同一球员更晚的那条：覆盖出图与发色码，位置留在首次出现处
                    out[i].1 = image;
                    out[i].2 = hair;
                    dup += 1;
                }
                None => {
                    seen.insert(e.uid.as_str(), out.len());
                    out.push((e.uid.clone(), image, hair));
                }
            }
        }
        (out, dup)
    };
    if dup > 0 {
        logger.warn(
            "image_ai",
            format!(
                "本批有 {dup} 条与同一球员重复：只按最后一次的出图写入 config.xml（一人一行），先前的图仅留在画廊"
            ),
        );
    }
    out
}

/// 批次自动替换的主体：入参全部显式（不走 State），单测直接钉行为。
/// 【执行时机】run_queue 全部收尾后调用**一次**：本批成功条目（含取消后仍在跑、自然收尾的那部分）
/// 逐张落盘到保存位置设置指定的目录（默认 `_generated/<池>/`；每张一个文件，无可合并），随后
/// **一轮**完成 config.xml 的改写、备份与快照同步。
/// 【为什么不是逐张走 save_and_replace】单张链每张都要「快照恢复 → 整读 → 备份 → 整写 → 快照回写」
/// （见 replace_single_face_impl），且 save_and_replace 是同步命令跑在主线程；批量 100 张 × 10 MB
/// 量级 config.xml 即数 GB I/O 加主线程长卡顿，备份轮转只留 `BACKUP_KEEP` 份还会把批次前状态挤掉
/// ——整批不可回滚。
/// dest_of：(uid, 本次生成发色码) → (基目录, 池子目录)（生产 = `resolve_save_base`；测试传替身）。
fn auto_replace_batch_inner(
    queue: &Mutex<gen_queue::QueueState>,
    batch_ids: &[String],
    scope: &AutoReplaceScope,
    data_dir: &Path,
    pattern: &str,
    dest_of: &dyn Fn(&str, Option<u8>) -> (PathBuf, String),
    mapping_cache: &Mutex<Vec<MappingEntry>>,
    snapshot_cache: &Mutex<Option<SnapshotCache>>,
    logger: &impl LogSink,
) -> AutoReplaceSummary {
    // 只取本批启动时圈定的条目（圈定口径见 successful_batch_images）。
    let picked = successful_batch_images(queue, batch_ids, logger);
    let mut summary =
        AutoReplaceSummary { total: picked.len() as u32, applied: 0, missed: 0, failed: 0 };
    if picked.is_empty() {
        return summary;
    }
    let img_dir = Path::new(&scope.img_dir);
    // ① 逐张落盘：失败逐条计数并跳过，不拖累整批（与单张链同一口径：画廊记录失败只告警）。
    let mut mappings: Vec<(String, String, String)> = Vec::with_capacity(picked.len());
    for (uid, image_id, hair_color) in &picked {
        let uid = uid.trim().to_string();
        let saved: Result<Option<(String, String)>, String> = (|| {
            let src = find_tmp_image(&image_ai::tmp_dir(data_dir), image_id)?;
            let (base, pool) = dest_of(&uid, *hair_color);
            let (target, _) = plan_save_target(&base, &pool, pattern, &uid, None)?;
            let target_dir = target.parent().unwrap_or(base.as_path());
            std::fs::create_dir_all(target_dir)
                .map_err(|e| format!("创建生成图目录失败（{}）: {e}", target_dir.display()))?;
            json_store::copy_atomic(&src, &target)?;
            if let Err(e) = image_ai::record_saved_image(data_dir, image_id, &target) {
                logger.warn("image_ai", format!("保存落点写入画廊记录失败（{image_id}）: {e}"));
            }
            // 映射的 from = 落点相对包根的目录 + 文件名（与单张链 replace_single_face_impl 同一推导）。
            // 落点在包外（自定义目录）时返回 None：图已安全落盘，但不能写映射。
            let target_str = target.to_string_lossy().to_string();
            Ok(xml_parser::parse_image_path_in_pack(&scope.img_dir, &target_str))
        })();
        match saved {
            Ok(Some((pack, image))) => mappings.push((uid, pack, image)),
            Ok(None) => {
                // 图已落盘但不在头像包内：按「未写入」计，不混进落盘失败。
                summary.missed += 1;
                logger.warn("image_ai", format!("自动替换未写映射：落点不在头像包内（{uid}）"));
            }
            Err(e) => {
                summary.failed += 1;
                logger.warn("image_ai", format!("自动替换落盘失败（{uid}）：{e}"));
            }
        }
    }
    // ② 一轮改写 config.xml：前置条件是「本档快照存在且能恢复到 live」。
    //    快照是 live 归属的唯一判据：缺失/恢复失败都不得继续改 live，否则会把别档残留
    //    原样固化成当前档的快照（串档）。此时图片已落盘，按「未写入」计数并由调用方提示。
    if !mappings.is_empty() {
        match apply_auto_replace_mappings(
            img_dir,
            &scope.snap,
            &mappings,
            scope.save_backup,
            mapping_cache,
            snapshot_cache,
            logger,
        ) {
            Ok(results) => {
                for hit in &results {
                    if *hit {
                        summary.applied += 1;
                    } else {
                        summary.missed += 1;
                    }
                }
            }
            Err(e) => {
                summary.missed += mappings.len() as u32;
                // 只断言确定的事：没有映射写进去、快照没动。live 是否已被归位由归位处自己的日志说明。
                logger.error(
                    "image_ai",
                    format!(
                        "自动替换已中止：{e}；没有写入任何映射，存档快照未改动（图片已落盘，可稍后手动「保存并替换」）"
                    ),
                );
            }
        }
    }
    logger.info(
        "image_ai",
        format!(
            "全自动批次自动替换完成：写入 {}/{} 条（未写入 {}，落盘失败 {}）→ {}",
            summary.applied, summary.total, summary.missed, summary.failed, scope.img_dir
        ),
    );
    summary
}

/// 批次自动替换的「写表」一段：快照归位 → 批量改行/追加 → 缓存与快照同步。
/// 【快照是硬前置条件】live config.xml 全档共享，没有别的信号能判断它属于哪一档；
/// 快照缺失或恢复失败时必须整批中止，绝不能把当前 live 当作本档内容继续写——
/// 否则会把别档残留固化成当前档的快照（串档）。口径与单张链「无快照即拒绝」一致。
/// 【归位不是无条件覆盖】live 与快照一致就不写；不一致（切档恢复被跳过、手工编辑过）才归位，
/// 并在归位前留痕——开了备份时备份的正是被盖掉的那份 live。
/// 【写失败/零命中都不同步快照】只有 replace_many_lines 成功且至少命中一条时才 live→快照；
/// 否则保持快照原样，避免白轮转备份或把错误内容固化进快照。
fn apply_auto_replace_mappings(
    img_dir: &Path,
    snap: &Path,
    mappings: &[(String, String, String)],
    save_backup: bool,
    mapping_cache: &Mutex<Vec<MappingEntry>>,
    snapshot_cache: &Mutex<Option<SnapshotCache>>,
    logger: &impl LogSink,
) -> Result<Vec<bool>, String> {
    if !snap.is_file() {
        return Err(format!(
            "本档在当前头像包还没有存档快照（{}），无法确定 live config.xml 的归属",
            snap.display()
        ));
    }
    // 【归位前先比对】live 与快照逐字节一致时根本不用覆盖（省掉一次整份写），这也是常态。
    // 不一致才是需要留痕的异常：切档恢复被静默跳过、用户在文本编辑器里改过 config.xml，
    // 都会让 live 带上快照里没有的内容——归位会把这部分内容盖掉，所以必须先说清楚。
    // 读不出（权限/占用）按「不一致」处理：照常走归位，由下面的 copy_atomic 给出真实错误。
    let live_path = img_dir.join("config.xml");
    let live_bytes = std::fs::read(&live_path).ok();
    let snap_bytes = std::fs::read(snap).ok();
    let aligned = matches!((&live_bytes, &snap_bytes), (Some(l), Some(s)) if l == s);
    // 【备份必须早于归位】开了「写入前备份」且 live 与快照不一致时：备份落在归位之前，
    // 保住的才是改动前的真实状态；归位之后再备，备出来的与快照一字不差，白占一个轮转槽位，
    // 用户想找回的「归位前那份」反倒没留下。此时下面的批量改行不再重复备份。
    let backed_up = if aligned {
        false
    } else {
        if let (Some(l), Some(s)) = (&live_bytes, &snap_bytes) {
            logger.warn(
                "image_ai",
                format!(
                    "live config.xml 与本档快照不一致（live {} 字节 / 快照 {} 字节），将按快照归位、覆盖 live",
                    l.len(),
                    s.len()
                ),
            );
        }
        // 备份失败就停在这里：live 一个字节都还没动，带着「没备份成功」继续覆盖才是真危险。
        let backed_up = if save_backup && live_bytes.is_some() {
            xml_parser::backup_rotation(&live_path, img_dir)
                .map_err(|e| format!("归位前备份 live config.xml 失败，未归位也未改写：{e}"))?;
            true
        } else {
            false
        };
        json_store::copy_atomic(snap, &live_path)
            .map_err(|e| format!("恢复本档现有映射失败（{}）：{e}", snap.display()))?;
        logger.info("image_ai", "已按本档快照归位 live config.xml");
        backed_up
    };
    let results = xml_parser::replace_many_lines(img_dir, mappings, save_backup && !backed_up)?;
    // 【未命中就不动快照】results 全 false 说明 replace_many_lines 一行都没写（其内部 changed=false）；
    // 此时再 overwrite_snapshot 只是把刚归位的 live 原样写回，白轮转一份快照备份。
    // 写失败（Err）已在上一行经 `?` 提前返回，同样不会走到快照同步。
    if !results.iter().any(|hit| *hit) {
        // 措辞只说确定的事实：没有写入任何映射、快照未动。live 此刻是否被归位过，
        // 由上面归位时的那条日志负责说明，这里不再断言「config.xml 未改动」。
        logger.warn(
            "image_ai",
            "自动替换未命中任何映射行：没有写入任何映射，存档快照未改动",
        );
        return Ok(results);
    }
    // 内存映射缓存同步（与 replace_single_face_impl 同口径）：预览不必等下次整表解析。
    {
        let mut cache = mapping_cache.lock().unwrap();
        for ((uid, pack, image), hit) in mappings.iter().zip(results.iter()) {
            if !hit {
                continue;
            }
            match cache.iter_mut().find(|m| m.uid == *uid) {
                Some(m) => {
                    m.ethnicity = pack.clone();
                    m.image = image.clone();
                }
                None => cache.push(MappingEntry {
                    uid: uid.clone(),
                    ethnicity: pack.clone(),
                    image: image.clone(),
                }),
            }
        }
    }
    // 快照同步一轮：live → 本档快照整份覆盖（自带轮转备份），快照预览缓存命中的条目就地更新。
    match xml_parser::overwrite_snapshot(&img_dir.join("config.xml"), snap) {
        Ok(_) => {
            let snap_str = snap.to_string_lossy().to_string();
            let mut cache = snapshot_cache.lock().unwrap();
            if let Some(c) = cache.as_mut() {
                if c.xml_path == snap_str {
                    for ((uid, pack, image), hit) in mappings.iter().zip(results.iter()) {
                        if !hit {
                            continue;
                        }
                        match c.entries.iter_mut().find(|e| e.uid == *uid) {
                            Some(e) => {
                                e.ethnicity = pack.clone();
                                e.image = image.clone();
                            }
                            None => c.entries.push(MappingEntry {
                                uid: uid.clone(),
                                ethnicity: pack.clone(),
                                image: image.clone(),
                            }),
                        }
                    }
                }
            }
        }
        Err(e) => logger.warn("image_ai", format!("自动替换同步存档快照失败：{e}")),
    }
    Ok(results)
}

/// 生产接线：从 AppState 取队列/缓存/配置，池解析走 resolve_pool。
/// 【持锁写完】进入即占用全局写锁（running）并持有到整批落盘/写表/同步快照结束；
/// 期间切档切组、单人保存、批量替换、新批次启动都会被明确拒绝/跳过。
/// 与手动批量替换撞车时整批让路（日志留痕，图仍在画廊可手动保存）。
fn run_auto_replace_batch(
    state: &State<'_, AppState>,
    batch_ids: Vec<String>,
    scope: AutoReplaceScope,
) -> AutoReplaceSummary {
    let Some(_write_guard) = RunningGuard::acquire(&state.running) else {
        state.logger.warn(
            "image_ai",
            "全自动收尾替换被跳过：其他写档任务（批量替换/单人保存/切档）正在进行（图片已在画廊，可稍后手动「保存并替换」）",
        );
        // 汇总口径与正常路径一致：total/missed 都按「本批成功出图的条目数」计，
        // 不把生成失败/取消的条目也算成「未写入」。图仍在画廊，可稍后手动「保存并替换」。
        let total = successful_batch_images(&state.queue, &batch_ids, &*state.logger).len() as u32;
        return AutoReplaceSummary { total, applied: 0, missed: total, failed: 0 };
    };
    let pattern = state.image.lock().unwrap().settings.naming_pattern.clone();
    // 标准四判定整批只算一次：逐人算会为同一份目录结构重复扫盘。
    let std4_pack = pack_is_standard4(state, &scope.img_dir);
    let img_dir = Path::new(&scope.img_dir);
    let settings = scope.save_settings.clone();
    auto_replace_batch_inner(
        &state.queue,
        &batch_ids,
        &scope,
        &state.data_dir,
        &pattern,
        &|uid: &str, hair: Option<u8>| {
            let four_code = if std4_pack { std4_code_dir_for(state, uid, hair) } else { None };
            let fallback = if std4_pack {
                four_code.clone().unwrap_or_default()
            } else {
                resolve_pool(state, uid, false, hair)
            };
            resolve_save_base(img_dir, &settings, std4_pack, four_code.as_deref(), &fallback)
        },
        &state.mapping_cache,
        &state.snapshot_cache,
        &*state.logger,
    )
}

/// 「保存并替换」的落点预览：`base` = 当前保存位置设置的基目录（默认 `<当前组>/_generated`；
/// 正式四段目录为头像包根；自定义目录为所选目录），`rel` = 相对 base 的可编辑部分
/// （球员所属池/四码目录 + 命名模板展开，已做同名避让）。前端把两段拼起来展示，用户只改 rel。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveTargetPreview {
    pub base: String,
    pub rel: String,
    /// 落点所属存档与头像包：前端把它显示在弹窗里，并在提交时原样带回做一致性校验。
    /// 不做这一步，弹窗打开后切档/切组，用户看着 A 的落点、写进 B 的 config.xml。
    pub profile: String,
    pub group: String,
}

#[tauri::command]
pub fn preview_save_target(
    state: State<'_, AppState>,
    uid: String,
    image_id: Option<String>,
) -> Result<SaveTargetPreview, String> {
    let uid = uid.trim().to_string();
    let (img_dir, cur_profile) = {
        let pm = state.pm.lock().unwrap();
        let group = pm
            .cur_group
            .clone()
            .ok_or("请先关联头像包（当前没有选中组），再保存并替换")?;
        (group, pm.cur_prf.clone())
    };
    let (pattern, settings) = {
        let cfg = state.image.lock().unwrap();
        (cfg.settings.naming_pattern.clone(), cfg.settings.clone())
    };
    // 传了 image_id 就按这张图的画廊记录回查「本次生成发色码」，让预览落点与
    // 实际保存（save_and_replace）用同一个码；没传（旧调用/无图上下文）回退 None。
    let hair = image_id
        .as_deref()
        .and_then(|id| image_ai::hair_color_code_for(&state.data_dir, id));
    let std4_pack = pack_is_standard4(&state, &img_dir);
    let four_code = std4_pack.then(|| std4_code_dir_for(&state, &uid, hair)).flatten();
    let fallback_pool = if std4_pack {
        four_code.clone().unwrap_or_default()
    } else {
        resolve_pool(&state, &uid, false, hair)
    };
    let (base, pool) = resolve_save_base(
        Path::new(&img_dir),
        &settings,
        std4_pack,
        four_code.as_deref(),
        &fallback_pool,
    );
    let (_, rel) = plan_save_target(&base, &pool, &pattern, &uid, None)?;
    // 分隔符统一成 "/"：前端把 base 与可编辑的 rel 直接拼起来展示，混用两种分隔符会读起来很别扭。
    Ok(SaveTargetPreview {
        base: base.to_string_lossy().replace('\\', "/"),
        rel,
        profile: cur_profile,
        group: img_dir,
    })
}

// 批量生成队列（gen_queue::run_queue 承担实际调度）

/// add_to_queue 的纯主体：先整批校验（不合规则原样返回 Err、队列不变），通过后才并入队列。
/// 抽成 pub(crate) 是为了让「整批拒绝时队列不变」这条契约可被单测直接钉住（命令层的 State 无法构造）。
pub(crate) fn add_to_queue_inner(
    cfg: &image_ai::Config,
    queue: &Mutex<gen_queue::QueueState>,
    entries: Vec<gen_queue::QueueEntry>,
) -> Result<Vec<gen_queue::QueueEntry>, image_ai::ImageGenError> {
    gen_queue::validate_entries(cfg, &entries)?;
    let mut q = queue.lock().unwrap();
    q.add(entries);
    Ok(q.snapshot())
}

/// 追加一批生成任务，返回追加后的全量快照（条目 id 由后端统一生成，前端以此为准）。
/// 任一条目不满足完整性/厂商约束即整批拒绝（防呆：避免跑一半才失败），返回该条目的结构化错误，队列不变。
#[tauri::command]
pub fn add_to_queue(
    state: State<'_, AppState>,
    entries: Vec<gen_queue::QueueEntry>,
) -> Result<Vec<gen_queue::QueueEntry>, image_ai::ImageGenError> {
    // 先 clone 出 cfg（语句末即释放）再锁 queue，保持全仓单一锁序 image → queue，避免反序加锁。
    let cfg = state.image.lock().unwrap().clone();
    add_to_queue_inner(&cfg, &state.queue, entries)
}

/// 按 id 批量移除条目，返回移除后的全量快照。
#[tauri::command]
pub fn remove_from_queue(
    state: State<'_, AppState>,
    ids: Vec<String>,
) -> Result<Vec<gen_queue::QueueEntry>, String> {
    let mut q = state.queue.lock().unwrap();
    q.remove(&ids);
    Ok(q.snapshot())
}

/// 清空队列，返回空快照。
#[tauri::command]
pub fn clear_queue(state: State<'_, AppState>) -> Result<Vec<gen_queue::QueueEntry>, String> {
    let mut q = state.queue.lock().unwrap();
    q.clear();
    Ok(q.snapshot())
}

/// 队列串行提交：一条跑完再发下一条。提交即计费，多线并行会在用户没点确认时翻倍账单；
/// settings.concurrency 无 UI 入口、也未经产品确认，故不参与实际调度。
const QUEUE_CONCURRENCY: u32 = 1;

/// 本批要跑的条目：`Queued ∩ 选中集`（ids = None 表示全部排队条目），保持队列顺序。
/// 与 run_queue 的筛选同口径；收尾自动替换的 `batch_ids` 只认这一份——上一轮遗留的成功条目
/// 不在其中，不得被重写。
fn selected_queued_entries<'a>(
    entries: &'a [gen_queue::QueueEntry],
    ids: Option<&[String]>,
) -> Vec<&'a gen_queue::QueueEntry> {
    let allow: Option<std::collections::HashSet<&str>> =
        ids.map(|v| v.iter().map(String::as_str).collect());
    entries
        .iter()
        .filter(|e| e.status == gen_queue::QueueStatus::Queued)
        .filter(|e| allow.as_ref().is_none_or(|a| a.contains(e.id.as_str())))
        .collect()
}

/// 启动批量生成：校验通过后把队列交给后台异步任务，命令本身立即返回。
/// 进度经事件推送（gen:queue:progress / gen:queue:finished），前端另行 query_queue 拉快照。
///
/// 【auto_replace = 「全自动」批次的收尾自动替换】true 时后台任务在 run_queue 收尾后
/// **一次性**应用本批成功条目（见 auto_replace_batch_inner）：一轮写 config.xml、一份备份，
/// 结果经 gen:queue:autoreplace 汇总推送。作用域（档/组/备份开关）在启动这一刻固化。
/// 【生成不因写表条件被拦】收尾替换需要的存档快照缺失时照样启动：只记一条 WARN，
/// 收尾汇总里按「未写入」计——图片仍会生成并落进头像包的 _generated 目录。
#[tauri::command]
pub async fn start_queue(
    app: AppHandle,
    state: State<'_, AppState>,
    ids: Option<Vec<String>>,
    auto_replace: Option<bool>,
    save_backup: Option<bool>,
    batch_id: Option<String>,
) -> Result<(), image_ai::ImageGenError> {
    // 前端生成并传入批次 id（保证「新一轮一开始」就有自己的标识，旧批迟到事件可被丢弃）；
    // 旧前端未传时用后端序号兜底，仅影响事件关联、不影响队列行为。
    let batch_id = batch_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("server-{}", AUTO_REPLACE_BATCH_SEQ.fetch_add(1, Ordering::Relaxed)));
    // 写档期间不启动新批次：旧批的收尾自动替换与新批生成可以并行（生成不写表），
    // 但两批的收尾替换会抢同一份 config.xml；这里先挡掉「写盘时又开批」的入口。
    if state.running.load(Ordering::SeqCst) {
        return Err(image_ai::ImageGenError::internal(BUSY_WRITING));
    }
    // 出锁前把后台任务需要的全部数据 clone 下来：std Mutex 绝不跨 await 持有。
    // 锁序固定为 image → image_keys → queue（与 generate_image 的 image → image_keys 同序）；
    // 每把锁都在各自语句末尾即释放，不与下一把嵌套持有——全仓单序可排除交叉加锁的死锁面。
    let cfg = state.image.lock().unwrap().clone();
    let keys = state.image_keys.lock().unwrap().clone();
    // queue 最后锁：重入检查、逐条 Key 校验与本批条目圈定都在这一层内完成（与在跑状态同源）。
    let mut batch_ids: Vec<String> = Vec::new();
    {
        let q = state.queue.lock().unwrap();
        // 已有任务在跑（存在 Running 条目）：拒绝重入。
        if q.entries.iter().any(|e| e.status == gen_queue::QueueStatus::Running) {
            return Err(image_ai::ImageGenError::internal("队列正在执行中"));
        }
        // 逐条校验**本次要跑**的条目 Key，任一缺失就整批不启动（跑一半才失败会白白烧掉前几条配额）；
        // 免 Key 协议（本地 ComfyUI）直接放行，口径与 generate_image 一致。
        // 只校验选中项：未选中的条目这次不提交，它们的 Key 缺不缺与本次无关。
        // 同一份选择结果既用于 Key 校验，也作为收尾自动替换的 batch_ids（上一轮遗留的成功条目不在内）。
        let picked = selected_queued_entries(&q.entries, ids.as_deref());
        batch_ids.reserve(picked.len());
        for e in picked {
            batch_ids.push(e.id.clone());
            let needs_key = cfg.provider(&e.req.provider_id).map(|p| p.kind.needs_key()).unwrap_or(true);
            if !needs_key {
                continue;
            }
            let ok = keys.get(&e.req.provider_id).is_some_and(|k| !k.trim().is_empty());
            if !ok {
                return Err(image_ai::ImageGenError::not_configured("请先输入该服务商 Key"));
            }
        }
    }
    // 作用域在启动这一刻固化：收尾替换只写这份档/组，运行中切档/切组不影响本批。
    let auto_scope = if auto_replace.unwrap_or(false) {
        let (img_dir, snap) = {
            let pm = state.pm.lock().unwrap();
            let img_dir = pm.cur_group.clone().ok_or_else(|| {
                image_ai::ImageGenError::not_configured("请先关联头像包（当前没有选中组），再使用全自动生成")
            })?;
            let snap = crate::paths::group_xml_path(&pm.user_cfg_path(), &pm.cur_prf, &img_dir);
            (img_dir, snap)
        };
        // 快照缺失不再拦启动：生成与写表是两件事，不该让「还没做过替换」的用户连图都生成不了。
        // 这里只提前留痕，让人在开跑前就从日志知道这批不会写表；收尾时
        // apply_auto_replace_mappings 按「未写入」计数并说明原因，图片仍在目标目录与画廊里。
        if !snap.is_file() {
            log::warn!(
                target: "image_ai",
                "本档在当前头像包还没有存档快照（{}），本批收尾的自动替换无法写入 config.xml；\
                 图照常生成并保存进头像包的目标目录（默认 _generated），先执行一次替换后再生成的批次即可自动写入",
                snap.display()
            );
        }
        Some(AutoReplaceScope {
            img_dir,
            snap,
            save_backup: save_backup.unwrap_or(false),
            // 保存位置设置随作用域在启动时固化：批量生成途中改设置不影响本批落点。
            save_settings: cfg.settings.clone(),
        })
    } else {
        None
    };
    let sink: Arc<dyn gen_queue::EventSink> = Arc::new(gen_queue::AppEventSink(app.clone()));
    let queue = Arc::clone(&state.queue);
    let data_dir = state.data_dir.clone();
    let executor: Arc<dyn gen_queue::GenExecutor> = Arc::new(gen_queue::RealExecutor);
    // 真实睡眠：重试退避经 spawn_blocking 睡（不阻塞异步运行时）。
    let sleeper: Arc<dyn gen_queue::Sleeper> = Arc::new(gen_queue::RealSleeper);
    let auto_ctx = auto_scope.map(|scope| (scope, batch_ids, batch_id.clone()));
    let app_for_apply = app.clone();
    tauri::async_runtime::spawn(async move {
        let (finished, failed, total) =
            gen_queue::run_queue(
                queue,
                data_dir,
                cfg,
                keys,
                QUEUE_CONCURRENCY,
                ids,
                executor,
                sleeper,
                sink,
                batch_id,
            )
            .await;
        log::info!(
            target: "image_ai",
            "批量生成队列结束：成功 {finished}，失败 {failed}，共 {total}"
        );
        if let Some((scope, batch_ids, batch_id)) = auto_ctx {
            // 收尾一次性应用：纯同步 I/O，放 spawn_blocking 不占异步运行时线程；
            // 汇总独立事件推送（finished 已先行到达，前端先见生成结果、再见替换结果）。
            // 开始事件先发：前端立刻禁用切档/保存（后端同时持有 running 写锁，双保险）。
            let _ = app.emit(
                GEN_QUEUE_AUTOREPLACE_START_EVENT,
                AutoReplaceStartPayload { batch_id: batch_id.clone() },
            );
            let summary = tauri::async_runtime::spawn_blocking(move || {
                let state = app_for_apply.state::<AppState>();
                run_auto_replace_batch(&state, batch_ids, scope)
            })
            .await
            .unwrap_or_else(|e| {
                log::error!(target: "image_ai", "全自动收尾替换线程异常退出：{e}");
                AutoReplaceSummary { total: 0, applied: 0, missed: 0, failed: 0 }
            });
            // 结束事件无条件发：即使 0 条可写（全失败/被跳过），前端也要退出「正在写入」态。
            // 带上 batchId：前端据此丢弃上一批迟到的事件，避免旧汇总挂到新批界面。
            let _ = app.emit(
                GEN_QUEUE_AUTOREPLACE_EVENT,
                AutoReplaceEventPayload { batch_id, summary },
            );
        }
    });
    Ok(())
}

/// 请求取消：只对「尚未提交」的请求生效——未派发的条目直接判「已取消」，在跑的那次请求
/// 已提交即已计费，等它返回并把结果落盘、记画廊。见 gen_queue::run_queue 的取消口径。
///
/// 【只落本批次的条目】`cancel_pending` 只碰 `active`（本批实际派发的 id）里的排队条目：
/// 用户没勾选、没参与本批的排队条目要原样留在队列里，不能被一起标成「已取消」。
///
/// 【为什么把未派发条目在这里就落终态】串行下调度循环要等手里的任务收尾才轮到下一条（可能
/// 数分钟），若由它来标，用户点了取消却一直看到「排队中」。此处标完直接把快照回传，前端
/// 立刻刷新；调度循环随后仍会按 id 走一遍取消分支，重复标注是幂等的。
#[tauri::command]
pub fn cancel_queue(state: State<'_, AppState>) -> Result<Vec<gen_queue::QueueEntry>, String> {
    let (snap, marked) = {
        let mut q = state.queue.lock().unwrap();
        q.cancel.cancel();
        let marked = q.cancel_pending();
        (q.snapshot(), marked)
    };
    state.logger.info(
        "image_ai",
        format!("用户请求取消批量生成（本批次未派发 {marked} 条）"),
    );
    Ok(snap)
}

/// 写回队列条目的生成参数（手动确认用）：只改 Queued 条目，状态/uid/name 不动。
/// 参数合法性不在这里判：`start_queue` 不做整批预检（`validate_entries` 只在入队时调用），
/// 执行期逐条校验，非法条目在该条上失败。
#[tauri::command]
pub fn update_queue_entries(
    state: State<'_, AppState>,
    entries: Vec<gen_queue::QueueEditArg>,
) -> Result<Vec<gen_queue::QueueEntry>, String> {
    let mut q = state.queue.lock().unwrap();
    // 整批在一次持锁内写完：别的 IPC 读不到「改了一半」的中间态。
    let applied = gen_queue::apply_queue_edits(&mut q.entries, &entries);
    log::info!(target: "image_ai", "手动确认写回队列参数：{applied} 条");
    Ok(q.snapshot())
}

/// 查询队列全量快照（条目状态/图片/错误都从这里拉）。
#[tauri::command]
pub fn query_queue(state: State<'_, AppState>) -> Result<Vec<gen_queue::QueueEntry>, String> {
    Ok(state.queue.lock().unwrap().snapshot())
}

// ===================== ⑧ 单元测试 ====================================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_ai::gen_queue::{QueueEntry, QueueState, QueueStatus};
    use crate::logger::ChannelLogger;

    #[test]
    fn scan_rtf_core_parses_summary() {
        let dir = tempfile::tempdir().unwrap();
        let rtf = dir.path().join("list.rtf");
        std::fs::write(
            &rtf,
            "| UID       | Nat  | 2nd Nat | Name          |    |    |   |\n\
             | 2000472008| ESP  | USA     | Pepe Sáenz    | 1  | 12 | 1 |\n\
             | 2002161479| BRA  |         | José·Milhomem | 1  | 16 | 3 |\n",
        )
        .unwrap();
        let logger = ChannelLogger::channel().0;
        let nat = nationality::current();
        let (summary, data, _) =
            scan_rtf_core(rtf.to_str().unwrap(), Arc::clone(&nat), &logger, &mut |_, _| {}).unwrap();
        assert_eq!(summary.total, 2);
        assert_eq!(summary.newgen, 2); // 两条 UID 均带 r- 前缀
        assert!(!summary.detailed); // 基础名单无拓展信息
        assert_eq!(summary.format, "基础名单");
        assert_eq!(summary.language, "English");
        assert_eq!(data.len(), 2);
        // 非法 RTF → Err，文案带「RTF 格式不合法」
        let bad = dir.path().join("bad.rtf");
        std::fs::write(&bad, "乱七八糟没有数据行").unwrap();
        let err = scan_rtf_core(bad.to_str().unwrap(), nat, &logger, &mut |_, _| {})
            .err()
            .unwrap();
        assert!(err.contains("RTF 格式不合法"), "{err}");
    }

    #[test]
    fn scan_rtf_core_uses_provided_nationality_table() {
        // 命令核心必须把传入的对照表交给扫描器：同一行「火星」在出厂默认下非法，
        // 注入自定义表后应解析成 ESP。防止未来改回 RtfScanner::new()。
        let dir = tempfile::tempdir().unwrap();
        let rtf = dir.path().join("list.rtf");
        std::fs::write(
            &rtf,
            "| 编号      | 国籍/地区籍 | 第二国籍 | 姓名   |    |    |   |\n\
             | 2000472008| 火星       |          | 火星人 | 1  | 12 | 1 |\n",
        )
        .unwrap();
        let doc = NationalityDoc {
            languages: vec!["English".into(), "简体中文".into()],
            codes: vec!["ESP".into()],
            mappings: vec![nationality::NationalityMapping {
                code: "ESP".into(),
                language: "简体中文".into(),
                name: "火星".into(),
            }],
        };
        let table = Arc::new(nationality::NationalityTable::from_doc(doc).unwrap());
        let logger = ChannelLogger::channel().0;
        let (summary, data, _) =
            scan_rtf_core(rtf.to_str().unwrap(), table, &logger, &mut |_, _| {}).unwrap();
        assert_eq!(summary.language, "简体中文");
        assert_eq!(data.len(), 1);
        assert_eq!(data[0].primary_nat, "ESP");
    }

    #[test]
    fn progress_dedup_keys_on_status_and_value_only() {
        // 替换流水线阶段内部逐项上报：计数每项都在变，但同一百分比只该发一条事件。
        // 这个用例正是为了防住「把 current/total 放进去重键」——那样等于没去重。
        let mut d = ProgressDedup { last: None };
        assert!(d.should_emit("映射球员头像…", 51));
        assert!(!d.should_emit("映射球员头像…", 51)); // 同百分比：计数变了也不重复发
        assert!(!d.should_emit("映射球员头像…", 51));
        assert!(d.should_emit("映射球员头像…", 52));
        assert!(d.should_emit("读取现有映射…", 52)); // 百分比相同但阶段名变了：要发
    }

    #[test]
    fn running_guard_resets_when_the_thread_panics() {
        // start_replace 的线程体 panic 时，running 也必须复位：否则界面全局禁用，
        // 也无法再发起新的替换。
        let flag = Arc::new(AtomicBool::new(true));
        let guard = RunningGuard(Arc::clone(&flag));
        let joined = std::thread::spawn(move || {
            let _guard = guard; // 与生产线程同形：守卫只挂在栈上
            panic!("模拟流水线 panic");
        })
        .join();
        assert!(joined.is_err());
        assert!(!flag.load(Ordering::SeqCst), "panic 后 running 未复位");
    }

    #[test]
    fn running_guard_acquire_is_exclusive_and_releases_on_drop() {
        // 统一写锁：占用期间第二个 acquire 必须失败（自动替换/单人保存/切档据此拒绝），
        // Drop 后必须可再次占用（否则一次异常会让全应用永久无法写档）。
        let flag = Arc::new(AtomicBool::new(false));
        let first = RunningGuard::acquire(&flag).expect("空闲时应能占用");
        assert!(flag.load(Ordering::SeqCst));
        assert!(RunningGuard::acquire(&flag).is_none(), "已占用时不得再次成功");
        drop(first);
        assert!(!flag.load(Ordering::SeqCst), "Drop 后应复位");
        assert!(RunningGuard::acquire(&flag).is_some(), "复位后应能重新占用");
    }

    #[test]
    fn wipe_if_poisoned_keeps_healthy_cache_and_unpoisons_the_broken_one() {
        // 未中毒的缓存原样保留：panic 若发生在不持锁的流水线里，「扫描RTF」的成果不该跟着一起丢。
        let healthy = Mutex::new(vec![1, 2, 3]);
        assert!(!wipe_if_poisoned(&healthy));
        assert_eq!(*healthy.lock().unwrap(), vec![1, 2, 3]);

        // 中毒的缓存作废，并且必须 clear_poison：中毒会永久粘在 Mutex 上，
        // 不作废的话之后每条命令的 lock().unwrap() 都会 panic（界面解禁了但一调就炸）。
        let broken = Arc::new(Mutex::new(vec![1]));
        let holder = Arc::clone(&broken);
        let _ = std::thread::spawn(move || {
            let _g = holder.lock().unwrap();
            panic!("中毒现场");
        })
        .join();
        assert!(broken.is_poisoned());
        assert!(wipe_if_poisoned(&broken));
        assert!(broken.lock().unwrap().is_empty(), "中毒的缓存应被清空");
        assert!(!broken.is_poisoned(), "清空后应解除中毒");
    }

    #[test]
    fn sync_group_snapshot_fills_cache_from_mapping_not_by_reparsing() {
        // 自动同步：把阶段4写下的 config.xml 备份到该档快照位置，并立即刷新快照缓存。
        // 缓存内容必须来自**传入的映射**，而不是回读刚写出的文件。
        // 这里故意让盘上的 config.xml 与传入映射不一致：若实现退回「重解析」，缓存里会是盘上那份。
        let tmp = tempfile::tempdir().unwrap();
        let img = tmp.path().join("pack");
        std::fs::create_dir_all(&img).unwrap();
        xml_parser::write_xml(
            &[MappingEntry {
                uid: "r-9999".into(),
                ethnicity: "Asian".into(),
                image: "stale".into(),
            }],
            &img,
            false,
        )
        .unwrap();
        let mapping = vec![MappingEntry {
            uid: "r-1001".into(),
            ethnicity: "SpanMed".into(),
            image: "img1".into(),
        }];
        let snap_path = tmp.path().join("档1").join("snap.xml");
        let cache = Mutex::new(None);
        let (logger, _rx) = ChannelLogger::channel();
        sync_group_snapshot(&snap_path, img.to_str().unwrap(), &mapping, &cache, &logger);

        let got = cache.lock().unwrap();
        let c = got.as_ref().expect("快照缓存应被填充");
        assert_eq!(c.entries, mapping, "缓存必须直填传入映射，而不是回读文件");
        assert_eq!(c.xml_path, snap_path.to_str().unwrap(), "缓存路径即快照预览查询的比对键");
        // 快照文件本身仍是「盘上 config.xml 的副本」（拷贝语义不变，与缓存内容无关），
        // 且写入会自动补建缺失的父目录。
        assert!(snap_path.is_file(), "快照文件应已生成（父目录一并补建）");
        let copied = xml_parser::parse_xml_entries(&snap_path).unwrap();
        assert_eq!(copied[0].uid, "r-9999", "快照文件是 config.xml 的拷贝");
    }

    #[test]
    fn sync_group_snapshot_without_config_xml_keeps_cache_untouched() {
        // 包内没有 config.xml（替换成功时不会发生）：不生成快照、也不动缓存里已有的数据。
        let tmp = tempfile::tempdir().unwrap();
        let img = tmp.path().join("pack");
        std::fs::create_dir_all(&img).unwrap();
        let snap_path = tmp.path().join("档1").join("graphics_pack_snapshot.xml");
        let cache = Mutex::new(Some(SnapshotCache {
            xml_path: "old_snapshot.xml".into(),
            entries: Vec::new(),
        }));
        let (logger, _rx) = ChannelLogger::channel();
        sync_group_snapshot(&snap_path, img.to_str().unwrap(), &[], &cache, &logger);

        assert!(!snap_path.is_file());
        let got = cache.lock().unwrap();
        assert_eq!(got.as_ref().unwrap().xml_path, "old_snapshot.xml");
    }

    // save_and_replace 的可纯测部分：命令本体依赖 State（单测不可构造），故把查找/命名/避让做成近纯函数覆盖。

    #[test]
    fn expand_naming_supports_uid_and_index_placeholders() {
        // 默认模板
        assert_eq!(expand_naming("{uid}_{index}", "p123", 1), "p123_1");
        // 字面量与占位符混排
        assert_eq!(expand_naming("gen-{uid}__{index}.v2", "p1", 12), "gen-p1__12.v2");
        // 未知占位符按字面量保留（不猜、不报错）
        assert_eq!(expand_naming("{uid}-{seq}-{index}", "p1", 2), "p1-{seq}-2");
        // 没有配对右括号：剩余内容原样
        assert_eq!(expand_naming("{uid}x{", "p1", 3), "p1x{");
        // 无占位符：纯字面量
        assert_eq!(expand_naming("static", "p1", 5), "static");
    }

    #[test]
    fn count_existing_only_counts_uid_prefixed_files() {
        let tmp = tempfile::tempdir().unwrap(); // TempDir 必须先绑定变量
        let dir = tmp.path().join("_generated");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("p123_1.png"), b"x").unwrap();
        std::fs::write(dir.join("p123_2.png"), b"x").unwrap();
        std::fs::write(dir.join("p123.png"), b"x").unwrap(); // 无 `_` 前缀：不算
        std::fs::write(dir.join("p12_3.png"), b"x").unwrap(); // 其他 uid 的前缀：不算
        std::fs::create_dir_all(dir.join("p123_9")).unwrap(); // 同名目录：不算
        assert_eq!(count_existing(&dir, "p123"), 2);
        assert_eq!(count_existing(&dir, "nobody"), 0);
    }

    #[test]
    fn next_free_target_counts_then_skips_collisions() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("_generated");
        std::fs::create_dir_all(&dir).unwrap();
        // 空目录：从 1 起
        assert_eq!(next_free_target(&dir, "{uid}_{index}", "p1").unwrap(), dir.join("p1_1.png"));
        // 已有 p1_1 与 p1_3（计数=2 → index=3 撞上 p1_3）：递增避让到 p1_4，
        // 计数与避让两道保障在同一条路径上都生效。
        std::fs::write(dir.join("p1_1.png"), b"x").unwrap();
        std::fs::write(dir.join("p1_3.png"), b"x").unwrap();
        assert_eq!(next_free_target(&dir, "{uid}_{index}", "p1").unwrap(), dir.join("p1_4.png"));
        // 模板不含 {index}：目标名恒定，已存在时递增也腾不出新名字 → 显式报错，绝不静默覆盖旧图
        std::fs::write(dir.join("fixed.png"), b"x").unwrap();
        let err = next_free_target(&dir, "fixed", "p1").unwrap_err();
        assert!(err.contains("命名模板"), "报错应指引补 {{index}}：{err}");
    }

    // ---- 生成图落点：池分层 / 用户可编辑路径 ------------------------------------------------------------------------

    #[test]
    fn normalize_rel_target_normalizes_and_rejects_unsafe() {
        // 分隔符归一 + 缺扩展名补 .png + 扩展名统一小写
        assert_eq!(normalize_rel_target("MENA/uid_1").unwrap(), "MENA/uid_1.png");
        assert_eq!(normalize_rel_target(r"WF\China\x.PNG").unwrap(), "WF/China/x.png");
        assert_eq!(normalize_rel_target("  /MENA/sub/x/  ").unwrap(), "MENA/sub/x.png");
        // 越界 / 隐藏段 / 绝对路径 / 重复 _generated / 非 png：一律拒绝
        for bad in ["", "../x.png", "a/./b.png", ".hidden/x.png", "C:/x.png", "_generated/x.png", "x.jpg"] {
            assert!(normalize_rel_target(bad).is_err(), "应拒绝：{bad}");
        }
        // 报错要能指导用户改：提到 .png 与 _generated
        assert!(normalize_rel_target("x.webp").unwrap_err().contains(".png"));
        assert!(normalize_rel_target("_generated/x.png").unwrap_err().contains("_generated"));
    }

    #[test]
    fn plan_save_target_layers_pool_then_honors_user_path() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("pack").join("_generated");
        std::fs::create_dir_all(&base).unwrap();

        // 默认：池作为子目录（多级池逐段镜像），文件名走命名模板
        let (abs, rel) = plan_save_target(&base, "MENA", "{uid}_{index}", "p1", None).unwrap();
        assert_eq!(abs, base.join("MENA").join("p1_1.png"));
        assert_eq!(rel, "MENA/p1_1.png");
        let (abs, rel) = plan_save_target(&base, "WF/China", "{uid}_{index}", "p1", None).unwrap();
        assert_eq!(abs, base.join("WF").join("China").join("p1_1.png"));
        assert_eq!(rel, "WF/China/p1_1.png");
        // 空池（平铺包 / 无映射球员）：落 _generated 根，不伪造目录
        let (abs, rel) = plan_save_target(&base, "", "{uid}_{index}", "p1", None).unwrap();
        assert_eq!(abs, base.join("p1_1.png"));
        assert_eq!(rel, "p1_1.png");

        // 用户改过的路径优先：缺扩展名补 .png；同名静默递增、绝不覆盖
        let (abs, rel) = plan_save_target(&base, "MENA", "{uid}_{index}", "p1", Some("MENA/custom")).unwrap();
        assert_eq!(abs, base.join("MENA").join("custom.png"));
        assert_eq!(rel, "MENA/custom.png");
        // 落盘前才建目录（规划本身无副作用）：这里手工补上，模拟「上一张已写过」
        std::fs::create_dir_all(base.join("MENA")).unwrap();
        std::fs::write(&abs, b"x").unwrap();
        let (abs, rel) =
            plan_save_target(&base, "MENA", "{uid}_{index}", "p1", Some("MENA/custom.png")).unwrap();
        assert_eq!(abs, base.join("MENA").join("custom_1.png"));
        assert_eq!(rel, "MENA/custom_1.png");
        // 根级路径：parent 为空时不能被 join("") 带出尾分隔符（否则 file_name 失效）
        let (abs, rel) = plan_save_target(&base, "MENA", "{uid}_{index}", "p1", Some("top.png")).unwrap();
        assert_eq!(abs, base.join("top.png"));
        assert_eq!(rel, "top.png");
    }

    #[test]
    fn resolve_save_base_covers_generated_formal_custom_and_fallbacks() {
        // 主题：保存位置设置 → 基目录/池子目录的唯一口径（默认保持既有行为）。
        let tmp = tempfile::tempdir().unwrap();
        let pack = tmp.path().join("pack");
        let mut s = image_ai::GenSettings::default();
        assert_eq!(s.save_mode, image_ai::SaveMode::Generated);
        assert!(s.custom_save_dir.is_empty());
        // 默认（另存到别处 + 未设自定义目录）：_generated + 池（当前行为）。
        let (base, pool) = resolve_save_base(&pack, &s, true, Some("3/12/2/7"), "3/12/2/7");
        assert_eq!(base, pack.join("_generated"));
        assert_eq!(pool, "3/12/2/7");
        // 另存到别处 + 自定义目录：基目录换成用户目录，池子目录保持同一口径。
        s.custom_save_dir = "D:/ai-out".into();
        let (base, pool) = resolve_save_base(&pack, &s, true, Some("3/12/2/7"), "3/12/2/7");
        assert_eq!(base, PathBuf::from("D:/ai-out"));
        assert_eq!(pool, "3/12/2/7");
        // 正式四段目录：标准四 + 四码齐全 → 包根 + 四码（直接进抽图池）。
        s.save_mode = image_ai::SaveMode::Formal;
        s.custom_save_dir = String::new();
        let (base, pool) = resolve_save_base(&pack, &s, true, Some("3/12/2/7"), "ignored");
        assert_eq!(base, pack);
        assert_eq!(pool, "3/12/2/7");
        // 码不全：回落到 _generated 根，不往包根或非法码目录写。
        let (base, pool) = resolve_save_base(&pack, &s, true, None, "");
        assert_eq!(base, pack.join("_generated"));
        assert_eq!(pool, "");
        // 非标准四：没有四段目录，回落 _generated + 原池口径。
        let (base, pool) = resolve_save_base(&pack, &s, false, None, "MENA");
        assert_eq!(base, pack.join("_generated"));
        assert_eq!(pool, "MENA");
    }

    #[test]
    fn derive_pool_standard4_branches_and_pack_detection() {
        // 主题：L9 —— derive_pool 标准四分支（四码齐全 / 缺肤色 / 发色 1 且 hair_color=None）
        // 与 pack_is_standard4 的标准四/Unknown 判定（缓存与浅层探测两条路径）。
        use crate::rtf_scanner::{DetailedInfo, PersonKind};
        let cfg = RuleConfig::builtin();
        let rec = |eth: &str, skin: Option<&str>, hair: &str, color: &str| PlayerRecord {
            uid: "r-1".into(),
            primary_nat: "ESP".into(),
            sec_nat: String::new(),
            name: "T".into(),
            hair_length: hair.into(),
            hair_color: color.into(),
            ethnicity_code: eth.into(),
            kind: PersonKind::PlayerMale,
            detailed: skin.map(|s| DetailedInfo { skin_code: s.into(), ..Default::default() }),
        };
        let img_dir = tempfile::tempdir().unwrap();
        let root = img_dir.path().to_str().unwrap();
        // ① 四码齐全 → 四码目录
        let full = rec("3", Some("12"), "2", "7");
        assert_eq!(derive_pool_with(Some(&full), root, true, None, &cfg), "3/12/2/7");
        // ② 缺肤色（基础名单）→ 空串（落 _generated 根）
        let no_skin = rec("3", None, "2", "7");
        assert_eq!(derive_pool_with(Some(&no_skin), root, true, None, &cfg), "");
        // ③ 发色 1（未知）且 hair_color=None → 四码目录照常，第四段为随机合法发色码 2–19
        let unknown = rec("3", Some("12"), "2", "1");
        let dir = derive_pool_with(Some(&unknown), root, true, None, &cfg);
        let seg: Vec<&str> = dir.split('/').collect();
        assert_eq!(&seg[..3], ["3", "12", "2"], "缺发色码仍应拼前三段：{dir}");
        let code: u8 = seg[3].parse().unwrap();
        assert!((2..=19).contains(&code), "随机发色码应在可生成码域内，实际 {code}");
        // 显式传入提示词选中的发色码 → 第四段就是该码（不再随机）
        assert_eq!(
            derive_pool_with(Some(&unknown), root, true, Some(9), &cfg),
            "3/12/2/9"
        );
        // 记录缺失 → 空串
        assert_eq!(derive_pool_with(None, root, true, None, &cfg), "");

        // ④ pack_is_standard4：标准四包（缓存 classify / 浅层完整性探测都认）与 Unknown 包都不误判。
        let std4 = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(std4.path().join("3/12/2/7")).unwrap();
        std::fs::write(std4.path().join("3/12/2/7/a1.png"), b"png").unwrap();
        let std4_root = std4.path().to_str().unwrap();
        let scan = facepack_scanner::scan_pack(std4_root).unwrap();
        assert!(pack_is_standard4_with(std4_root, &cfg, Some(&scan)));
        assert!(pack_is_standard4_with(std4_root, &cfg, None));

        let unknown = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(unknown.path().join("African")).unwrap();
        std::fs::create_dir_all(unknown.path().join("China")).unwrap();
        let unknown_root = unknown.path().to_str().unwrap();
        let scan = facepack_scanner::scan_pack(unknown_root).unwrap();
        assert!(!pack_is_standard4_with(unknown_root, &cfg, Some(&scan)));
        assert!(!pack_is_standard4_with(unknown_root, &cfg, None));
    }

    #[test]
    fn formal_four_code_plan_avoids_existing_files() {
        // 主题：正式四段目录落点 + 同名避让（自动命名与弹窗手改路径都不覆盖旧图）。
        let tmp = tempfile::tempdir().unwrap();
        let pack = tmp.path().join("pack");
        let dir = pack.join("3/12/2/7");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("u1_1.png"), b"old").unwrap();
        // 自动路径：已有 u1_1 → 递增到 u1_2。
        let (target, rel) = plan_save_target(&pack, "3/12/2/7", "{uid}_{index}", "u1", None).unwrap();
        assert_eq!(target, dir.join("u1_2.png"));
        assert_eq!(rel, "3/12/2/7/u1_2.png");
        // 弹窗手改路径撞名：追加 _1，旧文件逐字节保留。
        let (target, rel) = plan_save_target(
            &pack,
            "3/12/2/7",
            "{uid}_{index}",
            "u1",
            Some("3/12/2/7/u1_1.png"),
        )
        .unwrap();
        assert_eq!(target, dir.join("u1_1_1.png"));
        assert_eq!(rel, "3/12/2/7/u1_1_1.png");
        assert_eq!(std::fs::read(dir.join("u1_1.png")).unwrap(), b"old");
        // 同词干的 .jpg 也占名字：抽图池按词干识别，不能新写一个同 stem 的 .png 造成重复收集。
        std::fs::write(dir.join("u2_1.jpg"), b"jpg").unwrap();
        let (target, rel) = plan_save_target(
            &pack,
            "3/12/2/7",
            "{uid}_{index}",
            "u2",
            Some("3/12/2/7/u2_1.png"),
        )
        .unwrap();
        assert_eq!(target, dir.join("u2_1_1.png"));
        assert_eq!(rel, "3/12/2/7/u2_1_1.png");
    }

    #[test]
    fn auto_replace_batch_inner_formal_dest_writes_pool_dir_and_maps_it() {
        // 主题：批量收尾走同一保存位置口径 —— 正式四段目录落盘、映射 from 为四码路径，
        // 且不再额外写一份 `_generated`（不重复收集）。
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let img = dir.path().join("pack");
        std::fs::create_dir_all(img.join("3/12/2/7")).unwrap();
        std::fs::create_dir_all(image_ai::tmp_dir(&data_dir)).unwrap();
        xml_parser::write_xml(
            &[MappingEntry {
                uid: "r-2000472001".into(),
                ethnicity: "3/12/2/7".into(),
                image: "old1".into(),
            }],
            &img,
            false,
        )
        .unwrap();
        let snap = dir.path().join("snap.xml");
        std::fs::copy(img.join("config.xml"), &snap).unwrap();
        std::fs::write(image_ai::tmp_dir(&data_dir).join("img1.png"), b"png").unwrap();
        let mut q = QueueState::default();
        q.entries = vec![QueueEntry {
            id: "q1".into(),
            status: QueueStatus::Success,
            images: vec![image_ai::GenImage { id: "img1".into(), path: String::new(), bytes: 1 }],
            ..queue_entry("r-2000472001", "甲")
        }];
        let queue = Mutex::new(q);
        let scope = AutoReplaceScope {
            img_dir: img.to_string_lossy().to_string(),
            snap: snap.clone(),
            save_backup: false,
            save_settings: image_ai::GenSettings::default(),
        };
        let mapping_cache: Mutex<Vec<MappingEntry>> = Mutex::new(Vec::new());
        let snapshot_cache: Mutex<Option<SnapshotCache>> = Mutex::new(None);
        let (logger, _rx) = ChannelLogger::channel();
        let summary = auto_replace_batch_inner(
            &queue,
            &["q1".to_string()],
            &scope,
            &data_dir,
            "{uid}_{index}",
            &|_, _| (img.clone(), "3/12/2/7".to_string()),
            &mapping_cache,
            &snapshot_cache,
            &logger,
        );
        assert_eq!(summary, AutoReplaceSummary { total: 1, applied: 1, missed: 0, failed: 0 });
        assert!(img.join("3/12/2/7/r-2000472001_1.png").is_file());
        assert!(!img.join("_generated").exists(), "正式目录模式不得再写一份 _generated");
        let parsed = xml_parser::parse_xml(&img.join("config.xml")).unwrap();
        assert_eq!(parsed["r-2000472001"].ethnicity, "3/12/2/7");
        assert_eq!(parsed["r-2000472001"].image, "r-2000472001_1");
    }

    #[test]
    fn pick_existing_pool_prefers_nationality_dir_then_ethnicity() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // 两个目录都在：国籍同名目录优先（与标准二的候选顺序一致）
        std::fs::create_dir_all(root.join("CHN")).unwrap();
        std::fs::create_dir_all(root.join("Asian")).unwrap();
        assert_eq!(pick_existing_pool(root, "CHN", "Asian"), "CHN");
        // 国籍目录不在：退到种族目录
        std::fs::create_dir_all(root.join("Seasian")).unwrap();
        assert_eq!(pick_existing_pool(root, "TLS", "Seasian"), "Seasian");
        // 两个都不在 / 候选为空：返回空串（落根，不凭空造池目录）
        assert_eq!(pick_existing_pool(root, "XXX", "Yyy"), "");
        assert_eq!(pick_existing_pool(root, "", ""), "");
        // 越界片段被剥掉：`../Asian` 归一成包内的 `Asian`，结果永远不会越出包根
        assert_eq!(pick_existing_pool(root, "..", "../Asian"), "Asian");
    }

    #[test]
    fn sanitize_pool_drops_segments_that_escape_pack() {
        // 正常池原样保留（多级）；越界/隐藏/盘符段整段丢弃
        assert_eq!(sanitize_pool("MENA"), "MENA");
        assert_eq!(sanitize_pool(r"WF\China"), "WF/China");
        assert_eq!(sanitize_pool("../../etc"), "etc");
        assert_eq!(sanitize_pool(".hidden/MENA"), "MENA");
        assert_eq!(sanitize_pool(""), "");
    }

    #[test]
    fn find_tmp_image_matches_by_stem_regardless_of_extension() {
        let tmp = tempfile::tempdir().unwrap(); // TempDir 必须先绑定变量
        let imgtmp = tmp.path().join(".imgtmp");
        std::fs::create_dir_all(&imgtmp).unwrap();
        // 扩展名不写死：按 file_stem 匹配（服务商响应决定扩展名）
        std::fs::write(imgtmp.join("abc.webp"), b"x").unwrap();
        std::fs::write(imgtmp.join("other.png"), b"x").unwrap();
        assert_eq!(find_tmp_image(&imgtmp, "abc").unwrap(), imgtmp.join("abc.webp"));
        // 不存在的 id：报错含「生成图中不存在」
        let err = find_tmp_image(&imgtmp, "missing").unwrap_err();
        assert!(err.contains("生成图中不存在"), "实际报错：{err}");
        // 临时目录整个不存在：读目录失败也给出可懂的中文报错
        let gone = tempfile::tempdir().unwrap();
        let empty = gone.path().join(".imgtmp");
        let err2 = find_tmp_image(&empty, "abc").unwrap_err();
        assert!(err2.contains("临时目录"), "实际报错：{err2}");
    }

    // ---- 批量队列的命令层契约 ---------------------------------------------------------------------------------------

    /// 造一条干净的排队条目（id 留空：由 QueueState::add 统一补发）。
    /// 本助手随用例从队列单测迁到此处——「整批拒绝时队列不变」是命令层的契约，
    /// 队列模块只负责 `validate_entries` 本身。
    fn queue_entry(uid: &str, name: &str) -> QueueEntry {
        QueueEntry {
            id: String::new(),
            uid: uid.into(),
            name: name.into(),
            req: image_ai::GenRequest {
                provider_id: "openai".into(),
                model: "gpt-image-1".into(),
                prompt: "一张脸".into(),
                size: "1024x1024".into(),
                uid: Some(uid.into()),
                name: Some(name.into()),
                // 前端提交的请求不带能力快照（由 validate_entries / generate 用服务商配置回填）。
                ..image_ai::test_req_base()
            },
            status: QueueStatus::Queued,
            images: vec![],
            error: String::new(),
            error_kind: None,
            attempts: 0,
        }
    }

    #[test]
    fn add_to_queue_inner_rejects_whole_batch_and_leaves_queue_unchanged() {
        // 命令层契约（add_to_queue_inner）：整批校验失败时队列必须原样不动——合法条目也不得并入。
        let cfg = image_ai::Config::builtin();
        let queue = Mutex::new(QueueState::default());
        // 预置一条既有条目，证明失败不会动到既有内容。
        queue.lock().unwrap().add(vec![queue_entry("u0", "已有")]);
        let before = queue.lock().unwrap().snapshot();

        let mut bad = queue_entry("u2", "乙");
        bad.req.n = 99;
        let batch = vec![queue_entry("u1", "甲"), bad];
        let err = add_to_queue_inner(&cfg, &queue, batch).unwrap_err();
        assert_eq!(err.kind, image_ai::GenErrorKind::InvalidParam);

        let after = queue.lock().unwrap().snapshot();
        assert_eq!(after.len(), before.len(), "整批拒绝时队列条目数不变");
        assert_eq!(after[0].uid, "u0", "既有条目原样保留");
        assert!(
            after.iter().all(|e| e.uid != "u1"),
            "坏条目之外的合法条目也不得被并入队列"
        );
    }

    // ---- start_queue 的批次圈定：Queued ∩ 选中集，且保持队列顺序 ---------------------------------------------

    #[test]
    fn start_queue_selects_only_queued_entries_from_requested_ids() {
        let mk = |id: &str, status: QueueStatus| QueueEntry {
            id: id.into(),
            status,
            ..queue_entry("r-1", "甲")
        };
        let entries = vec![
            mk("q1", QueueStatus::Queued),
            mk("q2", QueueStatus::Success),
            mk("q3", QueueStatus::Queued),
            mk("q4", QueueStatus::Failed),
            mk("q5", QueueStatus::Queued),
        ];
        let ids_of = |v: Vec<&QueueEntry>| v.into_iter().map(|e| e.id.clone()).collect::<Vec<_>>();
        let pick = |ids: Option<&[String]>| ids_of(selected_queued_entries(&entries, ids));

        assert_eq!(pick(None), vec!["q1", "q3", "q5"], "未指定 ids = 全部排队条目");
        let selected: Vec<String> = ["q5", "q1", "q2"].iter().map(|s| s.to_string()).collect();
        assert_eq!(
            pick(Some(&selected)),
            vec!["q1", "q5"],
            "只取 Queued ∩ 选中集，且按队列顺序而非入参顺序"
        );
        let only_success: Vec<String> = vec!["q2".into()];
        assert!(pick(Some(&only_success)).is_empty(), "成功条目不参与新批次");
        let missing: Vec<String> = vec!["nope".into()];
        assert!(pick(Some(&missing)).is_empty());
    }

    // ---- 「全自动」批次的收尾自动替换（State 不可构造，测显式入参的内核心） -----------------------------------

    #[test]
    fn auto_replace_batch_inner_applies_batch_in_one_write() {
        // 场景：本批圈定 q1/q2/q3/q4——q1/q2 成功有图、q3 成功但临时图缺失、q4 失败；
        // q9 是上一轮遗留的成功条目（不在本批 ids，绝不重写）。备份开关开。
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let img = dir.path().join("pack");
        std::fs::create_dir_all(&img).unwrap();
        std::fs::create_dir_all(image_ai::tmp_dir(&data_dir)).unwrap();
        // 初始 config.xml（两条既有映射）+ 本档快照（初始 live 的拷贝）。
        // UID 用真实形态（r- + ≥4 位数字）：RECORD_RE 按此口径解析，1 位数字解析不到。
        xml_parser::write_xml(
            &[
                MappingEntry { uid: "r-2000472001".into(), ethnicity: "Old".into(), image: "old1".into() },
                MappingEntry { uid: "r-2000472002".into(), ethnicity: "Old".into(), image: "old2".into() },
            ],
            &img,
            false,
        )
        .unwrap();
        let snap = dir.path().join("snap.xml");
        std::fs::copy(img.join("config.xml"), &snap).unwrap();
        let before = std::fs::read_to_string(img.join("config.xml")).unwrap();
        // 临时图：img1/img2 在，img3 缺失（→ 落盘失败）。
        for id in ["img1", "img2"] {
            std::fs::write(image_ai::tmp_dir(&data_dir).join(format!("{id}.png")), b"png").unwrap();
        }
        let mk = |id: &str, uid: &str, status: QueueStatus, image_ids: &[&str]| QueueEntry {
            id: id.into(),
            status,
            images: image_ids
                .iter()
                .map(|i| image_ai::GenImage { id: (*i).into(), path: String::new(), bytes: 1 })
                .collect(),
            ..queue_entry(uid, uid)
        };
        let mut q = QueueState::default();
        q.entries = vec![
            mk("q1", "r-2000472001", QueueStatus::Success, &["img1"]),
            mk("q2", "r-2000472002", QueueStatus::Success, &["img2"]),
            mk("q3", "r-2000472003", QueueStatus::Success, &["img3"]),
            mk("q4", "r-2000472004", QueueStatus::Failed, &[]),
            mk("q9", "r-2000472009", QueueStatus::Success, &["img9"]), // 上一轮遗留：不在本批 ids
        ];
        let queue = Mutex::new(q);
        let scope = AutoReplaceScope {
            img_dir: img.to_string_lossy().to_string(),
            snap: snap.clone(),
            save_backup: true,
            save_settings: image_ai::GenSettings::default(),
        };
        let mapping_cache: Mutex<Vec<MappingEntry>> = Mutex::new(Vec::new());
        let snapshot_cache: Mutex<Option<SnapshotCache>> = Mutex::new(Some(SnapshotCache {
            xml_path: snap.to_string_lossy().to_string(),
            entries: Vec::new(),
        }));
        let (logger, _rx) = ChannelLogger::channel();
        let gen_base = img.join("_generated");
        let summary = auto_replace_batch_inner(
            &queue,
            &["q1".to_string(), "q2".to_string(), "q3".to_string(), "q4".to_string()],
            &scope,
            &data_dir,
            "{uid}_{index}",
            &|_, _| (gen_base.clone(), "PoolX".to_string()),
            &mapping_cache,
            &snapshot_cache,
            &logger,
        );
        // 汇总：参与 3 条（q4 失败不参与），写入 2，落盘失败 1（img3 缺失）。
        assert_eq!(summary, AutoReplaceSummary { total: 3, applied: 2, missed: 0, failed: 1 });
        // 图按池落进 _generated/；上一轮遗留条目（q9）绝不落盘。
        assert!(img.join("_generated/PoolX/r-2000472001_1.png").is_file());
        assert!(img.join("_generated/PoolX/r-2000472002_1.png").is_file());
        assert!(!img.join("_generated/PoolX/r-2000472009_1.png").exists());
        // config.xml：两行被改写为新落点（from 带扩展名前的 stem，见 parse_image_path_in_pack）。
        let parsed = xml_parser::parse_xml(&img.join("config.xml")).unwrap();
        assert_eq!(parsed["r-2000472001"].ethnicity, "_generated/PoolX");
        assert_eq!(parsed["r-2000472001"].image, "r-2000472001_1");
        assert_eq!(parsed["r-2000472002"].image, "r-2000472002_1");
        // 恰一份备份 = 批次前状态（对照逐张链 N 份轮转互相挤掉批次前状态）。
        let backups: Vec<_> = std::fs::read_dir(&img)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("config_backup_"))
            .collect();
        assert_eq!(backups.len(), 1, "批量改写只该打一份备份");
        assert_eq!(std::fs::read_to_string(backups[0].path()).unwrap(), before);
        // 快照与 live 一致（收尾同步一轮）；两份缓存就位。
        assert_eq!(
            std::fs::read_to_string(&snap).unwrap(),
            std::fs::read_to_string(img.join("config.xml")).unwrap()
        );
        assert_eq!(mapping_cache.lock().unwrap().len(), 2);
        let sc = snapshot_cache.lock().unwrap();
        let sc = sc.as_ref().unwrap();
        assert_eq!(
            sc.entries.iter().find(|e| e.uid == "r-2000472001").unwrap().image,
            "r-2000472001_1"
        );
    }

    #[test]
    fn auto_replace_batch_inner_skips_when_nothing_succeeded() {
        // 本批全部失败/取消：不碰任何文件（无图可落、无表可写），汇总全零。
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("pack");
        std::fs::create_dir_all(&img).unwrap();
        let scope = AutoReplaceScope {
            img_dir: img.to_string_lossy().to_string(),
            snap: dir.path().join("snap.xml"),
            save_backup: true,
            save_settings: image_ai::GenSettings::default(),
        };
        let mut q = QueueState::default();
        q.entries = vec![mk_failed("q1")];
        let queue = Mutex::new(q);
        let mapping_cache: Mutex<Vec<MappingEntry>> = Mutex::new(Vec::new());
        let snapshot_cache: Mutex<Option<SnapshotCache>> = Mutex::new(None);
        let (logger, _rx) = ChannelLogger::channel();
        let summary = auto_replace_batch_inner(
            &queue,
            &["q1".to_string()],
            &scope,
            dir.path(),
            "{uid}_{index}",
            &|_, _| (img.join("_generated"), String::new()),
            &mapping_cache,
            &snapshot_cache,
            &logger,
        );
        assert_eq!(summary, AutoReplaceSummary { total: 0, applied: 0, missed: 0, failed: 0 });
        assert!(!img.join("config.xml").exists(), "没有成功条目就不该碰 config.xml");

        fn mk_failed(id: &str) -> QueueEntry {
            QueueEntry { id: id.into(), status: QueueStatus::Failed, ..queue_entry("r-1", "甲") }
        }
    }

    #[test]
    fn auto_replace_batch_inner_aborts_when_snapshot_missing() {
        // H2 回归：本档在包内没有快照时，live config.xml 可能属于别的档。
        // 必须整批中止写表/写快照（图片可落盘并按「未写入」计数），
        // 绝不能把别档 live 固化成当前档的快照（串档）。
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let img = dir.path().join("pack");
        std::fs::create_dir_all(&img).unwrap();
        std::fs::create_dir_all(image_ai::tmp_dir(&data_dir)).unwrap();
        // live 是"别档内容"的替身：有映射、但本档没有对应快照。
        xml_parser::write_xml(
            &[MappingEntry {
                uid: "r-2000472001".into(),
                ethnicity: "Old".into(),
                image: "old1".into(),
            }],
            &img,
            false,
        )
        .unwrap();
        let before = std::fs::read_to_string(img.join("config.xml")).unwrap();
        std::fs::write(image_ai::tmp_dir(&data_dir).join("img1.png"), b"png").unwrap();
        let mut q = QueueState::default();
        q.entries = vec![QueueEntry {
            id: "q1".into(),
            status: QueueStatus::Success,
            images: vec![image_ai::GenImage { id: "img1".into(), path: String::new(), bytes: 1 }],
            ..queue_entry("r-2000472001", "甲")
        }];
        let queue = Mutex::new(q);
        let missing_snap = dir.path().join("no-such-snap.xml");
        let scope = AutoReplaceScope {
            img_dir: img.to_string_lossy().to_string(),
            snap: missing_snap.clone(),
            save_backup: true,
            save_settings: image_ai::GenSettings::default(),
        };
        let mapping_cache: Mutex<Vec<MappingEntry>> = Mutex::new(Vec::new());
        let snapshot_cache: Mutex<Option<SnapshotCache>> = Mutex::new(None);
        let (logger, _rx) = ChannelLogger::channel();
        let gen_base = img.join("_generated");
        let summary = auto_replace_batch_inner(
            &queue,
            &["q1".to_string()],
            &scope,
            &data_dir,
            "{uid}_{index}",
            &|_, _| (gen_base.clone(), "PoolX".to_string()),
            &mapping_cache,
            &snapshot_cache,
            &logger,
        );
        assert_eq!(summary, AutoReplaceSummary { total: 1, applied: 0, missed: 1, failed: 0 });
        assert_eq!(
            std::fs::read_to_string(img.join("config.xml")).unwrap(),
            before,
            "快照缺失时 live 必须原样保留"
        );
        assert!(!missing_snap.exists(), "不得用别档 live 创建本档快照");
        assert!(mapping_cache.lock().unwrap().is_empty(), "未写表不得更新映射缓存");
        assert!(
            !std::fs::read_dir(&img)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("config_backup_")),
            "中止时不该产生 config 备份"
        );
        // 图片已落盘进 _generated（画廊可继续用），只是映射没写。
        assert!(img.join("_generated/PoolX/r-2000472001_1.png").is_file());
    }

    #[test]
    fn apply_auto_replace_mappings_skips_snapshot_when_nothing_hit() {
        // M6 回归：replace_many_lines 成功但一行未命中（这里用缺结束标签让缺失 UID 无法追加）时，
        // 不得再 overwrite_snapshot：否则会把刚归位的 live 原样写回、白轮转一份快照备份。
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        // 没有 </list> / </records> 结束标签：缺失 UID 追加失败，results 全 false、changed=false。
        std::fs::write(pack.join("config.xml"), "<records>\n").unwrap();
        let snap = dir.path().join("snap.xml");
        std::fs::copy(pack.join("config.xml"), &snap).unwrap();
        let snap_before = std::fs::read_to_string(&snap).unwrap();
        let mappings = vec![(
            "r-2000472001".to_string(),
            "PoolX".to_string(),
            "img1".to_string(),
        )];
        let mapping_cache: Mutex<Vec<MappingEntry>> = Mutex::new(Vec::new());
        let snapshot_cache: Mutex<Option<SnapshotCache>> = Mutex::new(None);
        let (logger, _rx) = ChannelLogger::channel();
        let results = apply_auto_replace_mappings(
            &pack,
            &snap,
            &mappings,
            false,
            &mapping_cache,
            &snapshot_cache,
            &logger,
        )
        .unwrap();
        assert_eq!(results, vec![false], "一行未命中");
        assert_eq!(
            std::fs::read_to_string(&snap).unwrap(),
            snap_before,
            "零命中不得改动快照"
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            2,
            "零命中不得产生快照备份（目录里应只有 pack 与 snap.xml）"
        );
        assert!(mapping_cache.lock().unwrap().is_empty(), "零命中不得更新映射缓存");
    }

    #[test]
    fn apply_auto_replace_mappings_backs_up_live_before_restoring() {
        // live 与快照不一致（替身：用户在文本编辑器里给 live 多加了一条映射）且开了「写入前备份」。
        // 归位会盖掉这条手工映射，所以备份必须落在归位**之前**：备份内容 = 被盖掉的 live。
        // 归位之后那份与快照一字不差，备它没有意义；批量改行因此不再重复备份（恰好一份）。
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        let snap = dir.path().join("snap.xml");
        let in_snap = MappingEntry { uid: "r-2000472001".into(), ethnicity: "Old".into(), image: "old1".into() };
        xml_parser::write_xml(&[in_snap.clone()], &pack, false).unwrap();
        std::fs::copy(pack.join("config.xml"), &snap).unwrap();
        let manual = MappingEntry { uid: "r-2000472999".into(), ethnicity: "Manual".into(), image: "byhand".into() };
        xml_parser::write_xml(&[in_snap.clone(), manual.clone()], &pack, false).unwrap();
        let live_before = std::fs::read_to_string(pack.join("config.xml")).unwrap();
        let mappings = vec![("r-2000472001".to_string(), "PoolX".to_string(), "img1".to_string())];
        let mapping_cache: Mutex<Vec<MappingEntry>> = Mutex::new(Vec::new());
        let snapshot_cache: Mutex<Option<SnapshotCache>> = Mutex::new(None);
        let (logger, log_rx) = ChannelLogger::channel();
        let results = apply_auto_replace_mappings(
            &pack,
            &snap,
            &mappings,
            true,
            &mapping_cache,
            &snapshot_cache,
            &logger,
        )
        .unwrap();
        assert_eq!(results, vec![true]);
        let backups: Vec<_> = std::fs::read_dir(&pack)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("config_backup_"))
            .collect();
        assert_eq!(backups.len(), 1, "归位前的那份备份就是唯一的一份，批量改行不重复备份");
        assert_eq!(
            std::fs::read_to_string(backups[0].path()).unwrap(),
            live_before,
            "备份内容必须是被归位盖掉的 live（含手工映射），而不是归位后的快照副本"
        );
        // live = 快照 + 本批映射；手工那条按「先归位」被盖掉，只存在于备份里。
        let live = xml_parser::parse_xml(&pack.join("config.xml")).unwrap();
        assert_eq!(live["r-2000472001"].image, "img1");
        assert!(!live.contains_key("r-2000472999"));
        // 快照随 live 同步。
        let synced = xml_parser::parse_xml(&snap).unwrap();
        assert_eq!(synced["r-2000472001"].image, "img1");
        // 不一致这件事必须留痕（WARN），不能静默盖掉。
        let logs: Vec<crate::logger::LogLine> = log_rx.try_iter().collect();
        assert!(
            logs.iter().any(|l| l.level == "WARNING" && l.message.contains("不一致")),
            "live 与快照不一致应记 WARN：{logs:?}"
        );
    }

    #[test]
    fn apply_auto_replace_mappings_makes_no_backup_when_switch_off_and_live_aligned() {
        // 常态：live 与快照一致、备份开关关——不得凭空产生任何备份文件。
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        let snap = dir.path().join("snap.xml");
        xml_parser::write_xml(
            &[MappingEntry { uid: "r-2000472001".into(), ethnicity: "Old".into(), image: "old1".into() }],
            &pack,
            false,
        )
        .unwrap();
        std::fs::copy(pack.join("config.xml"), &snap).unwrap();
        let mappings = vec![("r-2000472001".to_string(), "PoolX".to_string(), "img1".to_string())];
        let mapping_cache: Mutex<Vec<MappingEntry>> = Mutex::new(Vec::new());
        let snapshot_cache: Mutex<Option<SnapshotCache>> = Mutex::new(None);
        let (logger, _rx) = ChannelLogger::channel();
        let results = apply_auto_replace_mappings(
            &pack, &snap, &mappings, false, &mapping_cache, &snapshot_cache, &logger,
        )
        .unwrap();
        assert_eq!(results, vec![true]);
        assert_eq!(
            xml_parser::parse_xml(&pack.join("config.xml")).unwrap()["r-2000472001"].image,
            "img1"
        );
        assert!(
            !std::fs::read_dir(&pack).unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains("backup")),
            "备份开关关闭时不得产生备份文件"
        );
    }

    #[test]
    fn successful_batch_images_counts_only_this_batch() {
        // 汇总口径的唯一来源：本批圈定里「成功且有图」的条目；失败、取消、不在本批的都不算。
        let mk = |id: &str, uid: &str, status: QueueStatus, image_ids: &[&str]| QueueEntry {
            id: id.into(),
            status,
            images: image_ids
                .iter()
                .map(|i| image_ai::GenImage { id: (*i).into(), path: String::new(), bytes: 1 })
                .collect(),
            ..queue_entry(uid, uid)
        };
        let mut q = QueueState::default();
        let mut q1 = mk("q1", "r-2000472001", QueueStatus::Success, &["img1", "img1b"]);
        q1.req.hair_color_code = Some(7); // 提示词渲染定下的发色码随条目带出
        q.entries = vec![
            q1,
            mk("q2", "r-2000472002", QueueStatus::Failed, &[]),
            mk("q3", "r-2000472003", QueueStatus::Success, &[]), // 成功但没图
            mk("q9", "r-2000472009", QueueStatus::Success, &["img9"]), // 上一轮遗留
        ];
        let queue = Mutex::new(q);
        let batch: Vec<String> = ["q1", "q2", "q3"].iter().map(|s| s.to_string()).collect();
        let (logger, _rx) = ChannelLogger::channel();
        assert_eq!(
            successful_batch_images(&queue, &batch, &logger),
            vec![("r-2000472001".to_string(), "img1".to_string(), Some(7))],
            "只算本批成功出图的；一人取第一张；发色码随条目带上供落点共用"
        );
    }

    #[test]
    fn successful_batch_images_folds_duplicate_uid_into_one() {
        // 同一球员在本批入队两次：只留一条（按最后一次的出图），否则先落的那张图没有映射指向它。
        let mk = |id: &str, uid: &str, image_id: &str| QueueEntry {
            id: id.into(),
            status: QueueStatus::Success,
            images: vec![image_ai::GenImage { id: image_id.into(), path: String::new(), bytes: 1 }],
            ..queue_entry(uid, uid)
        };
        let mut q = QueueState::default();
        let mut q1 = mk("q1", "r-2000472001", "img1");
        q1.req.hair_color_code = Some(3);
        let mut q3 = mk("q3", "r-2000472001", "img1b"); // 同一 UID 的第二次出图
        q3.req.hair_color_code = Some(9);
        q.entries = vec![
            q1,
            mk("q2", "r-2000472002", "img2"),
            q3,
        ];
        let queue = Mutex::new(q);
        let batch: Vec<String> = ["q1", "q2", "q3"].iter().map(|s| s.to_string()).collect();
        let (logger, log_rx) = ChannelLogger::channel();
        assert_eq!(
            successful_batch_images(&queue, &batch, &logger),
            vec![
                // 位置留在首次出现处，出图与发色码都取最后一次
                ("r-2000472001".to_string(), "img1b".to_string(), Some(9)),
                ("r-2000472002".to_string(), "img2".to_string(), None),
            ]
        );
        let logs: Vec<crate::logger::LogLine> = log_rx.try_iter().collect();
        assert!(
            logs.iter().any(|l| l.level == "WARNING" && l.message.contains("重复")),
            "去重必须留痕：{logs:?}"
        );
    }

    // ---- 替换的缓存唯一数据源契约（State/AppHandle 不可在单测构造，锁可测内核心） ------------------------------

    /// 造一个标准二头像包夹具（5 个种族目录 × 2 图），替换类用例复用。
    fn std2_pack(dir: &Path) -> PathBuf {
        let img = dir.join("pack");
        for eth in ["SpanMed", "Caucasian", "Central European", "African", "MENA"] {
            std::fs::create_dir_all(img.join(eth)).unwrap();
            for i in 0..2 {
                std::fs::write(img.join(eth).join(format!("e{i}.png")), b"png").unwrap();
            }
        }
        img
    }

    /// 两行基础 RTF 夹具（ESP/USA，uid 均带 r- 前缀）。
    fn basic_rtf(dir: &Path) -> PathBuf {
        let rtf = dir.join("list.rtf");
        std::fs::write(
            &rtf,
            "| UID       | Nat  | 2nd Nat | Name   |    |    |   |\n\
             | 2000472008| ESP  |         | Pepe   | 1  | 12 | 1 |\n\
             | 2000472009| USA  |         | John   | 1  | 12 | 0 |\n",
        )
        .unwrap();
        rtf
    }
    #[test]
    fn fallback_roster_meta_when_none() {
        // 缓存非空而摘要缺失（异常态）：兜底摘要六字段按名单实际构造 + WARN，run() 仍完成。
        let dir = tempfile::tempdir().unwrap();
        let rtf = basic_rtf(dir.path());
        let img = std2_pack(dir.path());
        let (logger, log_rx) = ChannelLogger::channel();
        // 扫描命令正常填缓存；这里不填摘要，模拟「缓存非空但摘要缺失」。
        let (_summary, data, _) =
            scan_rtf_core(rtf.to_str().unwrap(), nationality::current(), &logger, &mut |_, _| {}).unwrap();
        let roster = Arc::new(data);
        logger.warn("replace", "名单摘要缺失，使用兜底摘要");
        let meta = fallback_roster_meta(&roster);
        assert_eq!(meta.total, roster.len());
        assert_eq!(
            meta.newgen,
            roster.iter().filter(|r| r.uid.starts_with(crate::rtf_scanner::NEWGEN_UID_PREFIX)).count()
        );
        assert_eq!(meta.detailed, roster.iter().any(|r| r.detailed.is_some()));
        assert_eq!(meta.format, "FM 存档名单");
        assert_eq!(meta.format_code, crate::rtf_scanner::RtfFormat::ExtPlayer);
        assert_eq!(meta.language, "English");
        let logs: Vec<_> = log_rx.try_iter().collect();
        assert!(
            logs.iter().any(|l| l.level == "WARNING" && l.message.contains("兜底摘要")),
            "兜底必须留 WARN：{logs:?}"
        );
        // 带兜底摘要照常跑完：计数字段被 parse_stage 按全量覆写，格式三件套保留兜底值。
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
            roster: Arc::clone(&roster),
            roster_meta: meta,
        };
        let cancel = AtomicBool::new(false);
        let result = replace_flow::run(&params, &mut |_, _, _, _| {}, &cancel, &logger);
        assert_eq!(result.outcome, Outcome::Finished);
        let summary = result.roster.as_ref().unwrap();
        assert_eq!(summary.total, 2);
        assert_eq!(summary.total, roster.len());
        assert_eq!(summary.format_code, crate::rtf_scanner::RtfFormat::ExtPlayer);
    }

    #[test]
    fn replace_does_not_overwrite_rtf_cache() {
        // 替换成功不写回名单缓存（B 裁决/R9）：先仅随机人后放开过滤，第二次仍取回全量。
        let dir = tempfile::tempdir().unwrap();
        let rtf = basic_rtf(dir.path());
        let img = std2_pack(dir.path());
        let (logger, _log_rx) = ChannelLogger::channel();
        let (_summary, data, _) =
            scan_rtf_core(rtf.to_str().unwrap(), nationality::current(), &logger, &mut |_, _| {}).unwrap();
        // 名单 3 条：2 随机人 + 1 非随机人（uid 无 r- 前缀）。
        let mut mixed = data.clone();
        mixed.push(PlayerRecord {
            uid: "2000472099".to_string(),
            ..data[0].clone()
        });
        let cache = Arc::new(Mutex::new(mixed.clone()));
        let meta = fallback_roster_meta(&mixed);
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
            roster: Arc::new(mixed),
            roster_meta: meta,
        };
        let cancel = AtomicBool::new(false);
        let r1 = replace_flow::run(&params, &mut |_, _, _, _| {}, &cancel, &logger);
        assert_eq!(r1.outcome, Outcome::Finished);
        assert_eq!(r1.rtf_data.len(), 2, "仅随机人：参与替换 2 条");
        assert_eq!(cache.lock().unwrap().len(), 3, "替换成功不得覆盖名单缓存");
        // 第二次从同一缓存取快照（扫描成果仍在），放开过滤 → 取回全量。
        let snapshot = Arc::new(cache.lock().unwrap().clone());
        let params2 = ReplaceParams {
            filter_newgen: false,
            roster: snapshot,
            ..params
        };
        let r2 = replace_flow::run(&params2, &mut |_, _, _, _| {}, &cancel, &logger);
        assert_eq!(r2.outcome, Outcome::Finished);
        assert_eq!(r2.rtf_data.len(), 3, "缓存未被过滤子集覆盖，二次替换取回全量");
    }

    #[test]
    fn replace_finished_summary_matches_cache() {
        // 摘要按全量缓存口径（D2）：filter_newgen=true 时 total 仍等于缓存条数（与 query_players 一致）。
        let dir = tempfile::tempdir().unwrap();
        let rtf = basic_rtf(dir.path());
        let img = std2_pack(dir.path());
        let (logger, _log_rx) = ChannelLogger::channel();
        let (_summary, data, _) =
            scan_rtf_core(rtf.to_str().unwrap(), nationality::current(), &logger, &mut |_, _| {}).unwrap();
        let mut mixed = data.clone();
        mixed.push(PlayerRecord {
            uid: "2000472099".to_string(),
            ..data[0].clone()
        });
        let cache = Arc::new(Mutex::new(mixed.clone()));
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
            roster: Arc::new(mixed),
            roster_meta: fallback_roster_meta(&cache.lock().unwrap()),
        };
        let cancel = AtomicBool::new(false);
        let result = replace_flow::run(&params, &mut |_, _, _, _| {}, &cancel, &logger);
        assert_eq!(result.outcome, Outcome::Finished);
        let summary = result.roster.as_ref().unwrap();
        assert_eq!(summary.total, 3);
        assert_eq!(summary.total, cache.lock().unwrap().len(), "emit 载荷口径与缓存条数一致");
        assert_eq!(summary.newgen, 2, "随机人计数按全量缓存");
    }

    #[test]
    fn query_players_chunk_paging() {
        // 分块契约：limit 夹 1..=65536；offset 越界空 items 且 total 不变；逐块拼接 == 全量。
        let mk = |i: usize| PlayerRecord {
            uid: format!("r-{i}"),
            ..PlayerRecord::default()
        };
        let full: Vec<PlayerRecord> = (0..5).map(mk).collect();
        let cache = Mutex::new(Arc::new(full.clone()));
        let gen = AtomicU64::new(7);
        // limit=0（防呆）与 999999（超上限）都夹进 1..=65536。
        let c0 = query_players_chunk_of(&cache, &gen, 0, 0);
        assert_eq!((c0.items.len(), c0.total), (1, 5), "limit=0 夹到 1");
        assert_eq!(c0.generation, 7, "代次随块回传");
        let cbig = query_players_chunk_of(&cache, &gen, 0, 999_999);
        assert_eq!(cbig.items.len(), 5, "limit 超上限夹到 65536（大于总数即整表）");
        assert_eq!(cbig.total, 5);
        // offset 越界：空 items 且 total 不变（换代竞争下前端据 total + generation 判重取）。
        let cout = query_players_chunk_of(&cache, &gen, 5, 10);
        assert_eq!((cout.items.len(), cout.total), (0, 5));
        let cout2 = query_players_chunk_of(&cache, &gen, 100, 10);
        assert_eq!((cout2.items.len(), cout2.total), (0, 5));
        // 逐块拼接等于 query_players 的全量口径，每块 total 一致。
        let mut agg: Vec<PlayerRecord> = Vec::new();
        let mut off = 0usize;
        loop {
            let c = query_players_chunk_of(&cache, &gen, off, 2);
            assert_eq!(c.total, 5, "块间 total 必须一致");
            if c.items.is_empty() {
                break;
            }
            off += c.items.len();
            agg.extend(c.items);
        }
        assert_eq!(agg, full, "分块聚合应还原全量");
        // 同条数重填：total 不变但代次 +1，前端靠 generation 才能发现换代。
        gen.fetch_add(1, Ordering::SeqCst);
        let creload = query_players_chunk_of(&cache, &gen, 0, 2);
        assert_eq!((creload.total, creload.generation), (5, 8));
    }

    /// 还原替换的数据源解析：只认本快照的备份、按时间戳取最新、忽略同名不同档的其他文件。
    #[test]
    fn newest_snapshot_backup_picks_lately_rotated_copy() {
        let dir = tempfile::tempdir().unwrap();
        let snap = dir.path().join("graphics_a_snapshot-1a2b3c4d.xml");
        std::fs::write(&snap, "现况").unwrap();
        // 三个备份：时间戳字典序最大者才是「上一次写档之前」的那份
        for ts in ["20251231-235959", "20260101-000000", "20261206-214433"] {
            std::fs::write(
                dir.path().join(format!("graphics_a_snapshot-1a2b3c4d_backup_{ts}.xml")),
                ts,
            )
            .unwrap();
        }
        // 干扰项：别的存档/别的包的备份、以及非 xml 同名文件，都不得被选中
        std::fs::write(dir.path().join("graphics_b_snapshot-99999999_backup_20270101-000000.xml"), "别组").unwrap();
        std::fs::write(dir.path().join("graphics_a_snapshot-1a2b3c4d_backup_20280101-000000.txt"), "别类").unwrap();

        let picked = newest_snapshot_backup(&snap).expect("应找到备份");
        assert_eq!(picked.file_name().unwrap().to_string_lossy(), "graphics_a_snapshot-1a2b3c4d_backup_20261206-214433.xml");
        assert_eq!(std::fs::read_to_string(&picked).unwrap(), "20261206-214433");

        // 没有任何备份时返回 None：调用方据此报「还没有可还原的历史」，而不是当成空映射写回
        let bare = tempfile::tempdir().unwrap();
        let snap2 = bare.path().join("graphics_a_snapshot-1a2b3c4d.xml");
        std::fs::write(&snap2, "现况").unwrap();
        assert!(newest_snapshot_backup(&snap2).is_none());
    }

    /// 还原的取行口径：优先精确 UID，其次带 newgen 前缀的变体（同一球员两种形态）。
    #[test]
    fn restore_line_lookup_falls_back_to_prefixed_uid() {
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("graphics_a_snapshot-1a2b3c4d_backup_20261206-214433.xml");
        std::fs::write(
            &backup,
            r#"<record from="SpanMed/old" to="graphics/pictures/person/2000472008/portrait"/>"#,
        )
        .unwrap();
        let entries = xml_parser::parse_xml(&backup).unwrap();
        // 前端给的是裸 UID（无 r- 前缀）：变体兜底必须命中，否则还原会误报「上一次快照里没有该行」
        let hit = xml_parser::with_newgen_prefix_variants("2000472008")
            .iter()
            .find_map(|k| entries.get(k).map(|e| (k.clone(), e.clone())))
            .expect("变体兜底应命中");
        assert_eq!(hit.1.ethnicity, "SpanMed");
        assert_eq!(hit.1.image, "old");
    }

    /// 回归：还原是「沿备份链一次退一格」，而不是在两个状态之间来回切。
    /// 链（文件名升序 = 时间升序）：A3 → A2 → A（末位最新）；现况 B 由 A 换脸而来。
    #[test]
    fn restore_walks_back_one_backup_per_click() {
        let p = |ts: &str| PathBuf::from(format!("graphics_a_snapshot-1a2b3c4d_backup_{ts}.xml"));
        let (a3, a2, a) = (p("20240101-000000"), p("20250101-000000"), p("20260101-000000"));
        let mut list = vec![a3.clone(), a2.clone(), a.clone()];

        // 第 1 次点击（无游标）：取链尾 A，并压栈保存「点还原之前」的状态
        match next_restore_target(&list, None) {
            RestoreStep::Start(p) => assert_eq!(p, a),
            _ => panic!("第 1 次应从链顶开始"),
        }
        // 压栈 = 轮转出还原前的 B：链变成 A3, A2, A, B；游标记 (目标 A, 栈顶 B)
        let b = p("20261206-223000");
        list.push(b.clone());
        let mut cursor = RestoreCursor { target: a.clone(), newest: b.clone() };

        // 第 2 次：取「A 的更早一份」= A2，不压栈 → 栈顶仍是 B
        match next_restore_target(&list, Some(&cursor)) {
            RestoreStep::Older(p) => assert_eq!(p, a2),
            _ => panic!("第 2 次应退到 A2"),
        }
        cursor.target = a2;
        assert_eq!(cursor.newest, b, "不压栈，栈顶不该变");

        // 第 3 次：取「A2 的更早一份」= A3
        match next_restore_target(&list, Some(&cursor)) {
            RestoreStep::Older(p) => assert_eq!(p, a3),
            _ => panic!("第 3 次应退到 A3"),
        }
        cursor.target = a3;

        // 第 4 次：A3 已是最早的一份 → 无可再退（不会绕回 B，更不会在 A/B 之间循环）
        assert!(matches!(next_restore_target(&list, Some(&cursor)), RestoreStep::Exhausted));

        // 期间若有新的写档（栈顶变成更晚的一份），旧回退链作废，重新从新栈顶开始
        list.push(p("20261206-230000"));
        assert!(
            matches!(next_restore_target(&list, Some(&cursor)), RestoreStep::Start(_)),
            "栈顶变了应重新开始，而不是接着旧游标往回退"
        );
    }
}
