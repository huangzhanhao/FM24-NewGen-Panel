//! Tauri 应用装配：模块声明、插件与状态注册、命令登记。
//!
//! 【装配流程】run() 按固定次序装配：确定应用数据目录（日志 target 注册时就要用）→
//! 注册插件（dialog / opener / 官方日志插件，日志第三路 target 接自研内存缓冲）→
//! setup 里建目录、迁移旧版数据、编程式创建主窗口、装日志门面与 panic hook、
//! 初始化 ProfileManager、导出标准规则默认文件、托管 AppState → 启动日志批推线程 →
//! 登记全部前端可调用命令。
//!
//! 【命令登记】前端 invoke("命令名") 调到 commands 里带 #[tauri::command] 的函数；
//! 新增命令必须同时登记在 invoke_handler 列表，否则前端调用报「命令未找到」。

mod assets; // 编译期内嵌的只读映射表（国籍翻译、config.xml 模板、标准规则与 AI 文生图出厂默认）
mod commands; // Tauri 命令层：前端可调用的所有函数都在这里
mod face_mapper; // 核心算法：球员 → 头像图片的映射
mod facepack_scanner; // 头像包扫描器：包布局扫描与标准判定（FolderList 来自 templates，不硬编码）
mod fm_parser; // .fm 存档解析器（FM24：zstd 容器 + 名池/人员块/槽位绑定 + 名单字段还原）
mod fm_memory; // 运行中的 FM 进程内存读取器（与 .fm 路线产出同一份名单结构）
mod image_ai; // AI 文生图：契约/配置/模板渲染/生成编排/画廊记录/批量队列（协议见 image_ai_providers，命令在 commands.rs）
mod image_ai_providers; // AI 文生图适配器族（openai/volcano/dashscope/siliconflow/modelscope/comfyui 协议适配）
mod json_store; // JSON 配置的原子读写
mod logger; // 日志系统（log 门面 + 官方插件管道；自研内存缓冲与批量事件见模块头）
mod nationality; // 国籍对照表（三字码 ↔ 各语言全称；出厂默认 + data/nationalities.json 用户副本）
mod paging; // 通用分页契约（日志/名单/快照预览共用 total+items）
mod paths; // 路径规范化工具
mod profile_manager; // 存档（Profile）与头像包（组）管理
mod replace_flow; // 「Replace Faces」整条流水线
mod rtf_scanner; // RTF 扫描器：识别并解析 FM 导出的 RTF 名单（基础/拓展球员/拓展职员）
mod templates; // 头像包标准与抽图模型（一个标准一个自包含模块 + 规则配置聚合）
mod xml_parser; // 读写 config.xml（FM 认的头像映射配置）

use commands::AppState;
use logger::{LogMemory, LogSink, Logger};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use tauri::Manager; // app.handle() 取句柄（交给日志批推线程）
use tauri_plugin_log::{fern, RotationStrategy, Target, TargetKind, TimezoneStrategy};

/// 应用数据目录：开发调试 → 项目根目录 data/；正式分发 → 各平台的用户数据目录。
///
/// 【为什么不再放可执行文件旁】正式产物并非总能落在用户可写位置：Linux .deb 的二进制在
/// /usr/bin（普通用户无权建目录）、AppImage 挂在只读 squashfs、macOS 从 DMG 运行时所在卷
/// 只读——在 exe 旁创建 data/ 会直接失败，而 setup 里 create_dir_all 失败即中止启动。
/// 统一改用平台标准目录（普通用户恒可写，卸载重装数据不丢）：
/// - Windows：%APPDATA%\{identifier}（漫游配置）
/// - macOS：~/Library/Application Support/{identifier}
/// - Linux：$XDG_DATA_HOME（缺省 ~/.local/share）/{identifier}
///
/// 目录名 `identifier` 由 run() 从 tauri Context 读取（与 tauri.conf.json 同一来源，
/// 不再维护第二份常量）。失败时返回中文错误描述（供启动报错定位）。
fn app_data_dir(identifier: &str) -> Result<PathBuf, String> {
    if cfg!(debug_assertions) {
        // 开发模式：CARGO_MANIFEST_DIR 指向 src-tauri，取其父级（项目根）再拼 data。
        return Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .map(|root| root.join("data"))
            .ok_or_else(|| "无法定位项目根目录".to_string());
    }
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .ok_or_else(|| "无法定位用户数据目录（%APPDATA% 缺失）".to_string())?
    } else {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "无法定位用户数据目录（$HOME 缺失）".to_string())?;
        if cfg!(target_os = "macos") {
            home.join("Library").join("Application Support")
        } else {
            // Linux/XDG：规范规定相对路径的 XDG_DATA_HOME 应被忽略，回退默认值。
            match std::env::var_os("XDG_DATA_HOME") {
                Some(v) if Path::new(&v).is_absolute() => PathBuf::from(v),
                _ => home.join(".local").join("share"),
            }
        }
    };
    Ok(base.join(identifier))
}

/// 把旧版本的运行数据迁移到应用数据目录（首次运行、目标缺失时）。
/// v1 便携模式在 <exe>/data，标准模式在 %LOCALAPPDATA%/NewGAN Manager；
/// 改版前的 v2 便携构建同样写在 <exe>/data，故这两个候选一并覆盖。
///
/// 搬两样东西：`.user/`（存档、组配置、映射快照）与同级的几项配置
/// （见 `LEGACY_CONFIG_FILES` / `LEGACY_CONFIG_DIRS`）。只搬 `.user` 的旧实现会让升级用户
/// 看到「AI 服务商、规则、模板全部消失了」——它们同样在数据根目录里。
///
/// 本项目从旧版（Python v1）重写而来，老用户升级后需要把以前的配置自动搬到新位置，
/// 避免重新配置；仅在「新目录还没有对应数据」时才搬，已有的那份优先。
///
/// 【迁移失败绝不阻断启动】首个 IO 错误若用 `?` 抛出会让 `.setup()` 失败、Tauri 起不来——
/// 发布版没有控制台，用户看到的是「程序打不开」。故一律记警告后继续跑：v1 原件仍在原处，
/// 用户可以手工拷贝，也可以下次启动重试。
/// 【为什么先写暂存目录再 rename】「已迁移」不能只看 cfg.json 是否存在：NTFS 目录读序
/// 大致按字母，拷贝到一半失败时 cfg.json 往往已经落位，下次启动就会误判「迁移完成」，
/// 带着静默缺失的 v1 数据继续跑。暂存目录 + 一次性 rename 让「就位」要么整体发生要么没发生。
fn migrate_legacy_user_data(data_dir: &std::path::Path) {
    // 候选旧数据根按优先级排列：先可执行文件旁的 data（v1 便携模式 / 改版前的 v2 便携），
    // 再 Windows 标准安装位置 %LOCALAPPDATA%/NewGAN Manager（环境变量缺失时跳过）。
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(data) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("data")))
    {
        roots.push(data);
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        roots.push(PathBuf::from(local).join("NewGAN Manager"));
    }
    migrate_first_legacy(&roots, data_dir);
}

/// 旧数据根里除 `.user` 之外要一起搬过来的配置（白名单，不整目录照搬）。
/// 【为什么是白名单而不是整个目录】同级的 `.imgtmp/` 是会话临时图（启动即清）、`webview/`
/// 是浏览器缓存（可达数百 MB，跨盘复制只会拖慢首次启动）——搬过来没有价值。
/// 而下面这几项是用户真正的资产：AI 服务商与 Key 密文、国籍表副本、提示词模板、标准规则、
/// 画廊记录。只搬 `.user` 的旧实现会让升级后的用户看到「配置全没了」。
const LEGACY_CONFIG_FILES: [&str; 2] = ["image_ai.json", "nationalities.json"];
const LEGACY_CONFIG_DIRS: [&str; 2] = ["prompts", "rules"];

/// 从候选旧数据根里选第一个含 `.user/cfg.json` 的搬 `.user`，并把各根的兄弟配置补齐。
/// 【为什么单独成函数】生产侧候选由 exe/环境变量拼出，测试不便插手；这里只收显式路径。
/// - `.user` 只搬一次（第一个有效候选），且目标已就位就不再碰；
/// - 兄弟配置逐项**只在目标缺失时**搬：不同候选根可能各有一半数据，也允许用户先在 v2 里
///   建了自己的一份（那份优先，绝不覆盖）。
fn migrate_first_legacy(roots: &[PathBuf], data_dir: &std::path::Path) {
    for root in roots {
        let src = root.join(".user");
        if !is_migrated(&data_dir.join(".user")) && src.join("cfg.json").is_file() {
            migrate_from(&src, data_dir);
        }
        migrate_legacy_assets(root, data_dir);
    }
}

/// 补搬旧数据根下的兄弟配置（逐项进行，目标已存在即跳过；失败只告警不阻断启动）。
fn migrate_legacy_assets(src_root: &std::path::Path, data_dir: &std::path::Path) {
    for name in LEGACY_CONFIG_FILES {
        let (src, dst) = (src_root.join(name), data_dir.join(name));
        if !src.is_file() || dst.exists() {
            continue;
        }
        match std::fs::copy(&src, &dst) {
            Ok(_) => log::info!(target: "migrate", "已迁移旧配置 {name} → {}", dst.display()),
            Err(e) => log::warn!(
                target: "migrate",
                "旧配置 {name} 迁移失败（原件仍在 {}，下次启动会重试）：{e}",
                src.display()
            ),
        }
    }
    for name in LEGACY_CONFIG_DIRS {
        let (src, dst) = (src_root.join(name), data_dir.join(name));
        if !src.is_dir() || dst.exists() {
            continue;
        }
        match copy_dir_recursive(&src, &dst) {
            Ok(_) => log::info!(target: "migrate", "已迁移旧目录 {name}/ → {}", dst.display()),
            Err(e) => {
                log::warn!(
                    target: "migrate",
                    "旧目录 {name}/ 迁移未完成（原件仍在 {}）：{e}",
                    src.display()
                );
                // 半成品留在目标位置会因「已存在」挡住下次重试，整棵删掉。
                let _ = std::fs::remove_dir_all(&dst);
            }
        }
    }
    // 画廊记录：只搬这一个文件（同级的临时图不搬，启动时本就会清理）。
    let (src, dst) = (
        src_root.join(".imgtmp").join("gallery.json"),
        data_dir.join(".imgtmp").join("gallery.json"),
    );
    if !src.is_file() || dst.exists() {
        return;
    }
    if let Some(parent) = dst.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            log::warn!(target: "migrate", "画廊记录迁移失败（无法建目录）：{e}");
            return;
        }
    }
    match std::fs::copy(&src, &dst) {
        Ok(_) => log::info!(target: "migrate", "已迁移画廊记录 → {}", dst.display()),
        Err(e) => log::warn!(target: "migrate", "画廊记录迁移失败：{e}"),
    }
}

/// 迁移的核心一步：把 `src` 整体搬进 `data_dir/.user`（先写 `.user.migrating` 暂存，再一次 rename）。
/// 【为什么单独成函数】上面那层要从环境变量/可执行文件位置里挑候选目录，测试不便插手；
/// 这一层是纯路径参数，「绝不留下半个 .user」「绝不碰已有的 .user」两条都能直接校。
fn migrate_from(src: &std::path::Path, data_dir: &std::path::Path) {
    let dst = data_dir.join(".user");
    let tmp = data_dir.join(".user.migrating");
    // 上一次中断留下的暂存目录：里面只可能有本次迁移的副本，删掉重来才是正解。
    if tmp.exists() {
        log::warn!(target: "migrate", "清理上次未完成的迁移暂存目录：{}", tmp.display());
        if let Err(e) = std::fs::remove_dir_all(&tmp) {
            log::warn!(target: "migrate", "暂存目录清理失败，本次迁移放弃：{e}");
            return;
        }
    }
    if let Err(e) = copy_dir_recursive(src, &tmp) {
        log::warn!(
            target: "migrate",
            "旧版数据迁移未完成（原件仍在 {}，本次启动按现有配置继续，下次启动会重试）：{e}",
            src.display()
        );
        let _ = std::fs::remove_dir_all(&tmp); // 半成品整棵删掉，避免下次被当成完整数据
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, &dst) {
        // dst 已存在（例如迁移失败后用户已在 v2 里新建过配置）：不覆盖、不合并，把暂存丢掉，
        // v1 原件仍完整留在 src。这种并存的处置要用户自己决定，程序不该猜。
        log::warn!(
            target: "migrate",
            "迁移结果无法就位（{} 已存在或不可写）：{e}；旧数据仍完整保留在 {}，本次启动按现有配置继续",
            dst.display(),
            src.display()
        );
        let _ = std::fs::remove_dir_all(&tmp);
    } else {
        log::info!(target: "migrate", "旧版数据迁移完成：{} → {}", src.display(), dst.display());
    }
}

/// 「迁移已完成」的判据：存档索引与档名表都在。
/// 【为什么不能只看 cfg.json】它恰好是拷贝时最先落位的文件之一，半途失败时它已在、
/// profiles.json 却还没搬过来——按老口径下次启动就再也看不出这份数据是残缺的。
fn is_migrated(user_dir: &std::path::Path) -> bool {
    user_dir.join("cfg.json").is_file() && user_dir.join("profiles.json").is_file()
}

/// 递归拷贝整个目录（含子目录和文件）。Rust 标准库没有现成的「拷目录」，故手写。
fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in std::fs::read_dir(src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let to = dst.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir_recursive(&entry.path(), &to)?; // 子目录：递归拷贝
        } else {
            std::fs::copy(entry.path(), &to).map_err(|e| e.to_string())?; // 文件：直接拷
        }
    }
    Ok(())
}

/// 应用装配与启动主函数。
#[cfg_attr(mobile, tauri::mobile_entry_point)] // 移动端构建时标记为入口点（桌面端忽略）
pub fn run() {
    // 应用标识只从 tauri Context 取一份（tauri.conf.json 的 identifier）：数据目录名与
    // 安装/事件标识同源，避免两处常量漂移。Context 同时留给末尾 .run()，只构造一次。
    let context = tauri::generate_context!();
    // 数据目录必须先于插件装配确定：日志文件的 Folder target 在 .plugin() 注册时就要用到它
    // （插件 setup 先于应用 setup 运行，全局 logger 在应用 setup 第一行日志前已就位）。
    let data_dir = app_data_dir(&context.config().identifier).expect("无法定位应用数据目录");
    // 「正在替换」标志：交给 AppState 做重入保护与界面禁用（setup 里托管时用同一份 Arc）。
    let running = Arc::new(AtomicBool::new(false));
    // 内存环形缓冲 + 事件通道（logger.rs 自研补齐的部分）：Arc 一份给插件 fern 闭包，
    // 一份给 setup 里的 Logger；接收端最后交给后台聚批线程。
    let (memory, log_rx) = LogMemory::channel();
    let memory = Arc::new(memory);
    let memory_for_plugin = Arc::clone(&memory); // fern 闭包拿一份，setup 里的 Logger 拿原件
    tauri::Builder::default()
        // 官方插件：dialog 提供原生弹框与文件/目录选择，opener 提供打开外部链接/本地文件的
        // 能力；注册后前端才能通过对应的 JS API 调用它们。
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        // 官方日志插件（tauri-plugin-log）：log 门面 + stdout + 滚动文件三合一，
        // 依赖库（tauri/tao/wry…）的日志从此也汇入同一条管道。第三个 target 把
        // 原始记录交给自研 LogMemory（官方没有「回查历史」能力，见 logger.rs）。
        .plugin(
            tauri_plugin_log::Builder::new()
                .level(log::LevelFilter::Info) // 全局阈值：INFO 及以上才进管道
                .timezone_strategy(TimezoneStrategy::UseLocal) // 本地时区（与 v1 一致）
                .max_file_size(10 * 1024 * 1024) // 单文件 10MB，超过滚动（对齐 v1）
                .rotation_strategy(RotationStrategy::KeepSome(3)) // 保留最近 3 份滚动备份（对齐 v1 的 .1~.3）
                // 必须清掉插件根格式：fern 的父级格式化输出会「替换」record.args 再传给子
                // target（实测正文会被嵌套成 [时间][级别] 前缀套 v1 格式）。清掉后根直接透传
                // 原始 Record，各 target 自带格式互不污染（文件 v1 行/内存原始串）。
                .clear_format()
                .targets([
                    // ① 控制台：官方默认行样式（clear_format 后根不再兜底，此处自带；
                    //    样式对齐插件原输出：[日期][时间][级别][模块] 正文）。
                    Target::new(TargetKind::Stdout).format(|out, message, record| {
                        out.finish(format_args!(
                            "[{}][{}][{}] {}",
                            chrono::Local::now().format("%Y-%m-%d][%H:%M:%S"),
                            record.level(),
                            record.target(),
                            message
                        ))
                    }),
                    // ② 滚动文件：沿用 v1 的竖线分段行格式（格式实现在 logger::v1_line）。
                    //    官方 RotatingFile 负责开关文件与滚动，替代原手写 write_file/rotate。
                    //    【file_name 传词干】插件内部 join(词干).with_extension("log") 拼出
                    //    newgen-panel.log；滚动备份命名为 newgen-panel_日期_时间.log 并按
                    //    KeepSome(3) 保留最近 3 份（官方语义，替代 v1 的 .1/.2/.3）。
                    Target::new(TargetKind::Folder {
                        path: data_dir.clone(),
                        file_name: Some("newgen-panel".into()),
                    })
                    .format(|out, _message, record| {
                        out.finish(format_args!(
                            "{}",
                            logger::v1_line(
                                &chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
                                logger::level_label(record.level()),
                                record.target(),
                                &record.args().to_string(),
                            )
                        ))
                    }),
                    // ③ 内存环形缓冲（自研补齐）：fern 自定义输出拿到未经格式化的原始
                    // Record，组装 LogLine 入缓冲 + 事件通道，前端回查/实时增量都靠它。
                    Target::new(TargetKind::Dispatch(fern::Dispatch::new().chain(
                        fern::Output::call(move |record| memory_for_plugin.record(record)),
                    ))),
                ])
                .build(),
        )
        // 关窗不做任何拦截：× 直接退出（Tauri 默认行为）。替换中的 config.xml 与档景快照都走
        // tmp+rename 原子落盘，进程退出时正式文件要么旧要么新，不会有半截映射表。
        // .setup(...) 在应用启动、窗口创建前执行一次初始化。
        // 【move 捕获】Tauri 要求该闭包 'static，故把 data_dir / logger / running 等句柄的
        // 所有权交给它。
        .setup(move |app| {
            // 1) 应用数据目录（路径已在 run() 顶部确定，这里只补建目录）。
            std::fs::create_dir_all(&data_dir)?;
            // 数据目录位置写进启动日志：三端路径随平台不同，用户从日志抽屉一眼可查
            // （日志抽屉另有「打开数据目录」按钮直达，见前端 LogDrawer）。
            log::info!(target: "app", "应用数据目录：{}", data_dir.display());
            // 2) 尝试把旧版数据迁移过来（首次运行时）。失败只记警告，绝不阻断启动。
            //    这里用 log 门面而不是 Logger：官方日志插件在 setup 之前已装好全局 logger，
            //    自研 Logger 门面要到第 4 步才建起来，而迁移的失败恰恰必须被看见。
            migrate_legacy_user_data(&data_dir);

            // AI 文生图：清理上次临时图片、导出/补齐配置文件。失败不阻断启动。
            if let Err(e) = image_ai::Config::prepare_session(&data_dir) {
                log::warn!(target: "image_ai", "临时目录清理失败: {e}");
            }
            if let Err(e) = image_ai::Config::ensure_user_files(&data_dir) {
                log::warn!(target: "image_ai", "生图配置初始化失败: {e}");
            }

            // 3) 主窗口编程式创建（而非在 tauri.conf.json 里声明）：
            // 只有 Builder API 能指定 WebView 数据目录为绝对路径，把浏览器缓存/localStorage
            // 收进 <data>/webview，与运行数据同区管理（三端同一口径）。
            let webview_data = data_dir.join("webview");
            std::fs::create_dir_all(&webview_data)?;
            tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::default())
                .title("FM24 NewGen Panel") // 窗口标题
                .inner_size(1280.0, 800.0) // 初始内容区尺寸（宽×高，单位逻辑像素）
                .min_inner_size(860.0, 600.0) // 窗口拖小下限（低于此宽布局不再保证）
                .resizable(true) // 允许用户拖拽改变窗口大小
                .data_directory(webview_data) // 浏览器数据目录跟随应用数据目录
                .build()?;

            // 4) 日志门面：官方插件已在 setup 之前装好全局 logger，这里起手即可写。
            //    Logger 只携带「打开文件路径 + 回查缓冲」，写入经 log 门面走官方管道。
            let logger = Arc::new(Logger::new(&data_dir, memory));
            // panic hook：官方生态不覆盖 panic——补上，让崩溃现场进日志文件（默认 hook
            // 保留，stderr 照常输出）。
            let default_hook = std::panic::take_hook();
            let panic_logger = logger.clone();
            std::panic::set_hook(Box::new(move |info| {
                default_hook(info);
                panic_logger.error("panic", format!("{info}"));
            }));
            logger.info("app", "Starting Application v2");

            // 5) 初始化存档管理器（ProfileManager），读取或创建用户配置。
            //    并把日志出口交给它：切档时的档景（快照）存取异常必须进日志，
            //    而快照正是替换的判据，静默失败＝下次替换按旧档景判断（见 profile_manager 的 warn）。
            let mut pm = profile_manager::ProfileManager::new(None, &data_dir)?;
            pm.set_logger(logger.clone());

            // 5.5) 标准规则：首次运行把内置默认（assets/standardN.json）导出为用户可编辑文件
            //      （data/rules/standardN.json，已存在不覆盖）。失败不阻断启动，仅记警告。
            if let Err(e) = templates::ensure_user_files(&data_dir) {
                logger.warn("rules", format!("导出标准规则默认文件失败: {e}"));
            }
            // 5.6) 国籍对照表：同上，导出 data/nationalities.json 并安装为进程内当前表。
            // 【损坏不阻断启动】改坏 json 时用出厂默认继续跑、错误进日志；
            // 打开「国籍对照表」编辑器或扫描/替换会再次读盘并给出明确报错。
            if let Err(e) = nationality::ensure_user_file(&data_dir) {
                logger.warn("nationality", format!("导出国籍对照表默认文件失败: {e}"));
            }
            match nationality::load(&data_dir) {
                Ok(table) => nationality::install(std::sync::Arc::new(table)),
                Err(e) => logger.warn("nationality", format!("读取国籍对照表失败，本次使用出厂默认：{e}")),
            }

            // 6) app.manage(...) 把全局状态交给 Tauri 托管：之后任何命令函数只需在参数里写
            //    State<'_, AppState>，Tauri 就会自动把这个状态传进去。
            //    生图 Key 以密文存在配置里，启动时逐条解密进会话内存；解不开的按「未配置」
            //    处理（换机 / 重装 / 换账户），只记 warn，不阻断启动。
            let image_cfg = image_ai::Config::load(&data_dir).unwrap_or_else(|e| {
                log::warn!(target: "image_ai", "读取生图配置失败，使用出厂默认: {e}");
                image_ai::Config::builtin()
            });
            let image_keys = image_ai::load_stored_keys(&image_cfg.providers);
            app.manage(AppState {
                pm: Mutex::new(pm),                              // 存档管理器（互斥锁保护）
                logger: logger.clone(),                          // 日志器（Arc 共享）
                cancel: Arc::new(AtomicBool::new(false)),        // 「请求取消」标志
                running: Arc::clone(&running),                   // 「正在替换」标志
                rtf_cache: Arc::new(Mutex::new(Arc::new(Vec::new()))), // 最近一次解析的 RTF 球员缓存
                roster_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)), // 名单缓存代次（分块协议换代判据）
                roster_meta: Arc::new(Mutex::new(None)),         // 名单摘要伴随态（与 rtf_cache 同生共死）
                roster_origin: Arc::new(Mutex::new(None)),       // 名单缓存来源（kind + 路径；替换前判断能否复用）
                mapping_cache: Arc::new(Mutex::new(Vec::new())), // 最近一次生成的映射缓存
                faces_cache: Arc::new(Mutex::new(None)), // 「扫描头像」的包索引缓存（初始为空）
                snapshot_cache: Arc::new(Mutex::new(None)), // 快照解析缓存（「读取快照」/替换收尾写入；初始为空）
                image: Arc::new(Mutex::new(image_cfg)),
                image_keys: Arc::new(Mutex::new(image_keys)),
                queue: Arc::new(Mutex::new(image_ai::gen_queue::QueueState::default())), // 批量生成队列（条目 + cancel 标志）
                restore_cursor: Arc::new(Mutex::new(std::collections::HashMap::new())), // 「还原替换」回退链游标（会话级）
                data_dir, // 应用数据目录（标准规则在其下 rules/）
            });

            // 7) 启动一个后台线程，把日志按批通过事件（log:batch）推给前端。
            logger::spawn_emitter(app.handle().clone(), log_rx);
            Ok(())
        })
        // .invoke_handler(...) 登记「前端可调用」的命令列表：前端 api.ts 里
        // invoke("get_app_state") 就会调到 commands::get_app_state。新增命令必须在此登记。
        .invoke_handler(tauri::generate_handler![
            commands::get_app_state,          // 获取应用全局快照（存档/组/RTF/运行状态）
            commands::create_profile,         // 新建并激活存档
            commands::delete_profile,         // 删除存档
            commands::switch_profile,         // 切换存档（含快照存取）
            commands::select_image_directory, // 关联头像包目录（建组）
            commands::set_current_rtf,        // 设置当前组的 RTF 名单
            commands::set_current_fm,         // 设置当前组的 FM 存档（不清名单缓存）
            commands::set_current_group,      // 切换当前头像包（组）
            commands::delete_group,           // 删除组
            commands::validate_image_dirs,    // 校验 14 个种族目录是否齐全（仅测试与内部复用，前端不再调用）
            commands::check_integrity, // 检查完整性：识别头像包标准（图片直铺 / 标准二 14 目录 / 标准三 126 目录）并给出缺失目录
            commands::create_missing_dirs, // 批量创建缺失目录
            commands::scan_images,     // 扫描头像：建图片索引缓存（供替换复用），结果写日志
            commands::scan_rtf,        // 扫描RTF：解析名单并填充预览缓存，结果写日志
            commands::scan_fm,         // 扫描FM存档：解析 .fm 并填充预览缓存，结果写日志
            commands::scan_fm_memory,  // 运行游戏读取：读 FM 进程内存并填充预览缓存
            commands::probe_pack,      // 静默探活头像包（就绪胶囊用，不写日志/进度）
            commands::open_rules_dir,  // 打开标准规则目录（data/rules/，用户编辑 templateN.json）
            commands::open_snapshot_dir, // 打开传入 XML 所在目录（两行 config.xml 共用的「打开文件」按钮）
            commands::preview_profile, // 预览指定存档（下拉浏览展示，不切换当前档）
            commands::read_rule_file,  // 读取标准规则文件内容（规则编辑对话框）
            commands::save_rule_file,  // 保存标准规则文件（先校验 schema 再原子写回）
            commands::get_nationalities, // 读取国籍对照表（三字码 ↔ 各语言全称，编辑器数据源）
            commands::save_nationalities, // 保存国籍对照表（校验 + 原子写盘 + 立即生效）
            commands::preflight_replace, // 发起前预检：本次会不会清空本档既有映射（需要就先弹确认）
            commands::start_replace,   // 启动批量替换（后台线程）
            commands::cancel_replace,  // 请求取消正在进行的替换
            commands::query_players,   // 名单预览取全量（回归基准，前端不再调用）
            commands::query_players_chunk, // 名单预览分块取数（前端聚合，逐块校验 total）
            commands::query_players_by_uids, // 按 uid 批量取球员记录（队列坞条目行身份信息）
            commands::read_snapshot,   // 读取快照：解析存档 XML 快照并缓存（快照预览数据源）
            commands::query_snapshot,  // 快照预览取全量条目（imagePath 留空，按页解析）
            commands::query_snapshot_images, // 按前端当前页批量解析快照头像实际路径
            commands::preview_player,  // 预览单个球员的映射与头像
            commands::query_avatars,   // 名单预览头像列：按 UID 批量查快照/映射缓存里的头像路径
            commands::replace_single_face, // 单人换脸（「选择替换的头像」选完图即写入）
            commands::restore_single_face, // 单人还原：把该行恢复成上一次写档前的快照内容（「还原替换」）
            commands::reset_single_face, // 单人重掷：按标准规则给该球员重新抽图（「重掷替换」按钮）
            commands::read_image,      // 读取图片字节（前端转 blob 显示）
            commands::resolve_avatar,  // 解析名单「头像」列原文为包内图片路径（无前端调用点；界面走 query_avatars）
            commands::query_logs,      // 分页查询日志
            commands::get_image_ai_state, // 读取 AI 配置快照（服务商/模板/设置，前端初始化）
            commands::render_prompt,   // 渲染模板文本（{{变量|默认值}} 占位，缺省取默认值）
            commands::preview_prompt,  // 按球员数据源渲染模板（uid → build_vars → render）
            commands::save_provider,   // 新增/更新服务商配置（连同设置落盘 image_ai.json）
            commands::delete_provider, // 删除服务商配置（落盘 image_ai.json）
            commands::set_provider_key, // 记住/清除 API Key（密文落盘，会话内存保留明文）
            commands::get_provider_key_state, // 已配置 Key 的服务商 id 列表（只回 id，不回密文）
            commands::save_prompt_template, // 新增/更新提示词模板（落盘 prompts/templates.json）
            commands::delete_prompt_template, // 删除提示词模板（落盘 prompts/templates.json）
            commands::generate_image,  // 单张生成：调服务商出图（不跨 await 持锁）
            commands::get_gallery,     // 画廊记录：读持久清单 + 现算图片存在性
            commands::save_generated_image, // 生成图另存：从会话临时目录原子复制到目标路径
            commands::save_and_replace, // 保存并替换：生成图落盘 _generated/<池> 后复用单人换脸链
            commands::preview_save_target, // 保存并替换的落点预览（池 + 命名模板，供弹窗确认/修改）
            commands::add_to_queue,    // 批量生成：追加条目（返回快照）
            commands::remove_from_queue, // 批量生成：按 id 移除条目
            commands::clear_queue,     // 批量生成：清空队列
            commands::start_queue,     // 批量生成：启动队列（后台异步跑 run_queue）
            commands::update_queue_entries, // 批量生成：手动确认后写回条目参数（只改 Queued）
            commands::cancel_queue,    // 批量生成：请求取消（未启动条目判「已取消」）
            commands::query_queue      // 批量生成：查询队列全量快照
        ])
        // .run(...) 启动事件循环，阻塞直到窗口关闭；启动失败直接 panic。
        .run(context)
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一份 v1 形状的 .user：存档索引 + 档名表 + 一个档的子目录。
    fn v1_fixture(src: &Path) {
        std::fs::create_dir_all(src.join("档A")).unwrap();
        std::fs::write(src.join("cfg.json"), r#"{"prf":"档A"}"#).unwrap();
        std::fs::write(src.join("profiles.json"), r#"{"Profile":{"档A":true}}"#).unwrap();
        std::fs::write(
            src.join("档A").join("档A.json"),
            r#"{"img_dir":"C:\\pack"}"#,
        )
        .unwrap();
    }

    #[test]
    fn migrate_from_moves_the_whole_tree_and_leaves_no_temp_dir() {
        let data = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        v1_fixture(src.path());
        migrate_from(src.path(), data.path());

        let dst = data.path().join(".user");
        assert!(dst.join("cfg.json").is_file(), "存档索引没搬过来");
        assert!(dst.join("profiles.json").is_file(), "档名表没搬过来");
        assert!(
            dst.join("档A").join("档A.json").is_file(),
            "档子目录里的 json 没搬过来（递归拷贝漏了）"
        );
        assert!(
            !data.path().join(".user.migrating").exists(),
            "暂存目录没清掉"
        );
        // 原件留在原地：迁移是「搬一份副本过来」，不是「搬走」——失败时用户的数据必须还在。
        assert!(src.path().join("cfg.json").is_file());
    }

    #[test]
    fn migrate_from_never_touches_an_existing_user_dir() {
        // 迁移半途失败后用户已在 v2 里新建过配置：.user 已存在（残缺），绝不能被覆盖或合并。
        let data = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        v1_fixture(src.path());
        let dst = data.path().join(".user");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("cfg.json"), "v2 自己的内容").unwrap();

        migrate_from(src.path(), data.path());

        assert_eq!(
            std::fs::read_to_string(dst.join("cfg.json")).unwrap(),
            "v2 自己的内容"
        );
        assert!(
            !dst.join("profiles.json").is_file(),
            "不该把 v1 的文件补进 v2 的数据里"
        );
        assert!(
            !data.path().join(".user.migrating").exists(),
            "失败路径也要清掉暂存目录"
        );
    }

    #[test]
    fn migrate_first_legacy_also_brings_sibling_configs() {
        // 只搬 .user 是不够的：AI 配置/Key 密文、规则、模板、画廊记录都在同级。
        let root = tempfile::tempdir().unwrap();
        v1_fixture(&root.path().join(".user"));
        std::fs::write(root.path().join("image_ai.json"), "{}").unwrap();
        std::fs::write(root.path().join("nationalities.json"), "[]").unwrap();
        std::fs::create_dir_all(root.path().join("rules")).unwrap();
        std::fs::write(root.path().join("rules").join("standard2.json"), "{}").unwrap();
        std::fs::create_dir_all(root.path().join("prompts")).unwrap();
        std::fs::write(root.path().join("prompts").join("templates.json"), "{}").unwrap();
        std::fs::create_dir_all(root.path().join(".imgtmp")).unwrap();
        std::fs::write(root.path().join(".imgtmp").join("gallery.json"), "[]").unwrap();
        // 临时图与浏览器缓存不该搬。
        std::fs::write(root.path().join(".imgtmp").join("a1.png"), b"png").unwrap();
        std::fs::create_dir_all(root.path().join("webview")).unwrap();

        let data = tempfile::tempdir().unwrap();
        migrate_first_legacy(&[root.path().to_path_buf()], data.path());

        assert!(data.path().join(".user").join("cfg.json").is_file(), ".user 仍要搬");
        for f in ["image_ai.json", "nationalities.json", "rules/standard2.json", "prompts/templates.json"] {
            assert!(data.path().join(f).is_file(), "{f} 没搬过来");
        }
        assert!(
            data.path().join(".imgtmp").join("gallery.json").is_file(),
            "画廊记录没搬过来"
        );
        assert!(
            !data.path().join(".imgtmp").join("a1.png").exists(),
            "会话临时图不该搬"
        );
        assert!(!data.path().join("webview").exists(), "浏览器缓存不该搬");
    }

    #[test]
    fn migrate_first_legacy_keeps_existing_configs() {
        // 目标已有一份（用户已在 v2 里配置过）：兄弟配置一律不覆盖，`.user` 已就位也不重搬。
        let root = tempfile::tempdir().unwrap();
        v1_fixture(&root.path().join(".user"));
        std::fs::write(root.path().join("image_ai.json"), "旧版").unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join("image_ai.json"), "自己配的").unwrap();

        migrate_first_legacy(&[root.path().to_path_buf()], data.path());

        assert_eq!(
            std::fs::read_to_string(data.path().join("image_ai.json")).unwrap(),
            "自己配的"
        );
        assert!(data.path().join(".user").join("cfg.json").is_file());
    }

    #[test]
    fn migrate_first_legacy_skips_roots_without_user_cfg() {
        // 第一个候选没有 .user/cfg.json：必须继续看下一个，不能把「存在 .user」当成可迁移。
        let empty = tempfile::tempdir().unwrap();
        let good = tempfile::tempdir().unwrap();
        v1_fixture(&good.path().join(".user"));
        let data = tempfile::tempdir().unwrap();

        migrate_first_legacy(
            &[empty.path().to_path_buf(), good.path().to_path_buf()],
            data.path(),
        );

        assert!(data.path().join(".user").join("cfg.json").is_file());
    }

    #[test]
    fn migrate_first_legacy_leaves_the_source_untouched() {
        // 迁移是「复制一份过来」，不是「搬走」：v1/v2 旧安装必须仍能原样运行，用户可回退。
        // （迁移范围本身见 migrate_first_legacy_also_brings_sibling_configs：
        //   `.user` 与白名单里的兄弟配置会被复制，临时图与 webview 缓存不复制。）
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join(".user");
        std::fs::create_dir_all(&user).unwrap();
        v1_fixture(&user);
        std::fs::write(root.path().join("image_ai.json"), "{}").unwrap();
        std::fs::create_dir_all(root.path().join("rules")).unwrap();
        std::fs::write(root.path().join("rules").join("standard2.json"), "{}").unwrap();
        let data = tempfile::tempdir().unwrap();

        migrate_first_legacy(&[root.path().to_path_buf()], data.path());

        assert!(data.path().join(".user").join("cfg.json").is_file());
        assert!(root.path().join("image_ai.json").is_file(), "源侧兄弟文件必须原样保留");
        assert!(
            root.path().join(".user").join("profiles.json").is_file(),
            "源侧 .user 必须原样保留"
        );
        assert!(root.path().join("rules").join("standard2.json").is_file());
    }

    #[test]
    fn half_populated_user_dir_is_not_declared_migrated() {
        // 老口径只看 cfg.json：而它是拷贝时最先落位的文件之一 → 半途失败会被当成「已完成」，
        // 从此再没人知道这份数据缺了 profiles.json 和各档的 json。
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("cfg.json"), "{}").unwrap();
        assert!(!is_migrated(dir.path()));
        std::fs::write(dir.path().join("profiles.json"), "{}").unwrap();
        assert!(is_migrated(dir.path()));
    }
}
