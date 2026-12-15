#[allow(unused_imports)]
use tauri::{
    Emitter, LogicalPosition, LogicalSize, Manager, WebviewUrl, WebviewWindow, WindowEvent,
    image::Image,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
use tauri_plugin_updater::UpdaterExt;
use rdev::{listen, Event, EventType, Key};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
#[cfg(target_os = "macos")]
use tauri_plugin_notification::NotificationExt;

/// 应用 AppUserModelID（AUMID）。
///
/// 必须三处完全一致，否则 Windows 无法把 Toast 归属到本应用，
/// 通知上的「应用名」和「图标」会显示成空白/默认值：
///   1. main.rs 的 SetCurrentProcessExplicitAppUserModelID
///   2. tauri.conf.json 的 identifier
///   3. 注册表 HKCU\Software\Classes\AppUserModelId\<此值> 的 DisplayName / IconUri
///      （由 installer-hooks.nsh 在安装时写入）
pub const APP_ID: &str = "com.dev.pengmaitw";

/// 通知按钮：identifier -> 按钮文案。
/// 前端点击后 Rust 侧 wait_for_action 会收到 identifier，
/// 除了「忽略」以外的动作都视为「查看」，会恢复窗口并触发路由跳转。
const ACTION_VIEW: &str = "default";
const ACTION_IGNORE: &str = "ignore";

// ─────────────────────────── 自绘通知卡片窗口 ───────────────────────────
// 系统 toast 的外观由 Windows 绘制、应用改不了，所以改成自己开一个
// 无边框透明小窗，用本地 notify-popup.html 画卡片；主程序缩到托盘时
// 这个窗口依然存在，所以后台也能弹。

/// 通知卡片窗口的 label（对应 src/notify-popup.html）
const NOTIFY_POPUP_LABEL: &str = "notify_popup";
/// 卡片窗口宽度（逻辑像素；高度随内容动态变化）。
/// 需要放下「订单号 / 客户 / 下单产品 / 下单时间 / 金额」五列表格，
/// 订单号是 WEB+17 位（19 字符），太窄会把它挤成省略号。
const NOTIFY_POPUP_WIDTH: f64 = 600.0;
/// 距屏幕右下角的留白
const NOTIFY_POPUP_MARGIN: f64 = 16.0;

/// 后台定时检查更新的间隔。
/// 10 分钟：发版后员工不用重启壳也能很快收到更新提示；查的是一个静态 JSON，
/// 这点频率对 MinIO 没有压力。（原先 60 分钟——发版当天基本等于要重启才看得到。）
#[cfg(not(debug_assertions))]
const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(600);

/// 同一个版本两次提醒之间的最小间隔。
/// 只在本次运行内弹一次的话，员工没点、把右下角那条通知划掉了就再也看不到更新提示
/// （只能等重启壳）。所以同一个版本隔一段时间再提醒一次；远大于检查间隔，
/// 不会变成反复打扰。换了新版本号则立即重新提醒。
const UPDATE_REMIND_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// 发给通知卡片窗口的载荷。
#[derive(Clone, serde::Serialize)]
struct NotifyPopupPayload {
    /// 通知 id：点击「查看订单」时原样回传，前端据此查路由
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<i32>,
    title: String,
    body: String,
    /// 卡片图标类型：order / info / error
    kind: String,
    /// 有跳转目标时才显示「查看订单」按钮
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    /// 结构化订单信息（orderNo / customer / product / time / amount），
    /// 由前端原样透传，卡片按这些字段渲染成多列表格。
    /// 这里用 Value 而不定义结构体：字段由业务侧决定，壳只负责转发，
    /// 以后加字段不用改 exe 再发一版。
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<serde_json::Value>,
}

/// 计算卡片窗口位置：贴住主显示器工作区（work_area 已排除任务栏）的右下角。
/// 窗口尺寸是逻辑像素，work_area 是物理像素，这里统一换算成逻辑像素。
fn notify_popup_position(win: &WebviewWindow, height: f64) -> Option<(f64, f64)> {
    let monitor = win.primary_monitor().ok().flatten()?;
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    let area_x = area.position.x as f64 / scale;
    let area_y = area.position.y as f64 / scale;
    let area_w = area.size.width as f64 / scale;
    let area_h = area.size.height as f64 / scale;
    let x = area_x + area_w - NOTIFY_POPUP_WIDTH - NOTIFY_POPUP_MARGIN;
    let y = area_y + area_h - height - NOTIFY_POPUP_MARGIN;
    Some((x, y))
}

/// 取得（必要时创建）通知卡片窗口。窗口透明、无边框、置顶、不进任务栏、
/// 且 `.focused(false)`——弹通知时不抢焦点，不打断用户正在做的事。
fn ensure_notify_popup(app: &tauri::AppHandle) -> Option<WebviewWindow> {
    if let Some(w) = app.get_webview_window(NOTIFY_POPUP_LABEL) {
        return Some(w);
    }
    let builder = tauri::WebviewWindowBuilder::new(
        app,
        NOTIFY_POPUP_LABEL,
        WebviewUrl::App("notify-popup.html".into()),
    )
    .title("通知")
    .inner_size(NOTIFY_POPUP_WIDTH, 180.0)
    .resizable(false)
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .shadow(false)
    .focused(false)
    .visible(false);

    // transparent() 在 macOS 上被 #[cfg(any(not(target_os = "macos"), feature = "macos-private-api"))]
    // 门控（需要私有 API，仅 App Store 之外的分发可用），release 构建下未开该特性会直接编译失败。
    // 这里只在非 macOS 开启透明；macOS 退化为不透明窗口，卡片功能不受影响。
    #[cfg(not(target_os = "macos"))]
    let builder = builder.transparent(true);

    match builder.build() {
        Ok(w) => Some(w),
        Err(e) => {
            eprintln!("[notify-popup] 窗口创建失败: {e}");
            None
        }
    }
}

/// 桌宠窗口（AI小麦）：透明、无边框、置顶、不进任务栏，默认停在右下角。
/// 页面 /pet 会按聊天/提醒状态自己调 setSize/setPosition，所以这里只给初始尺寸与位置。
fn create_pet_window(app: &tauri::AppHandle, frontend_url: &str) -> Option<WebviewWindow> {
    if let Some(w) = app.get_webview_window("pet") {
        return Some(w);
    }
    let url = format!("{}/pet", frontend_url.trim_end_matches('/'));
    let parsed = match url.parse() {
        Ok(u) => u,
        Err(e) => {
            eprintln!("[pet] 地址不合法 {url}: {e}");
            return None;
        }
    };
    let builder = tauri::WebviewWindowBuilder::new(app, "pet", WebviewUrl::External(parsed))
        .title("AI小麦")
        // 尺寸跟页面里的 PET_SIZE 对齐（178×136，猫本体 118×88）；先隐藏，
        // 等前端首屏样式就绪后自己 show()，避免 WebView 还没上样式时闪一下白底
        .inner_size(178.0, 136.0)
        .resizable(false)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .shadow(false)
        .visible(false)
        // 允许把文件从资源管理器拖到桌宠上（HTML5 drop）
        .disable_drag_drop_handler()
        // 桌宠不是网页：右键别弹浏览器菜单（刷新/检查/另存为）
        .initialization_script(
            "window.addEventListener('contextmenu', function (e) { e.preventDefault(); }, false);",
        );

    // 透明窗口在 macOS 需要私有 API 特性，其他平台直接开；跟通知卡片同一套处理
    #[cfg(not(target_os = "macos"))]
    let builder = builder.transparent(true);

    let win = match builder.build() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("[pet] 桌宠窗口创建失败: {e}");
            return None;
        }
    };

    // 固定右下角（用逻辑坐标，适配高 DPI）
    if let Ok(Some(monitor)) = win.current_monitor() {
        let size = monitor.size().to_logical::<f64>(monitor.scale_factor());
        let x = size.width - 214.0 - 20.0;
        let y = size.height - 160.0 - 48.0;
        let _ = win.set_position(tauri::LogicalPosition::new(x, y));
    }

    // 兜底：页面正常会在首屏样式就绪后自己 show()；万一前端还是旧版 / 加载失败，
    // 3 秒后也把窗口露出来，免得员工装完新版发现桌宠不见了。
    let win_show = win.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        if !win_show.is_visible().unwrap_or(true) {
            let _ = win_show.show();
        }
    });

    Some(win)
}

/// 在屏幕右下角弹出一条自绘通知卡片。
/// 卡片常驻、不自动消失，直到用户点「忽略」/「查看订单」/ ✕。
fn show_notify_popup(
    app: &tauri::AppHandle,
    title: String,
    body: String,
    id: Option<i32>,
    data: Option<serde_json::Value>,
) -> Result<(), String> {
    let win = ensure_notify_popup(app).ok_or_else(|| "通知窗口创建失败".to_string())?;

    let payload = NotifyPopupPayload {
        id,
        title,
        body,
        kind: "order".into(),
        path: Some("/orders".into()),
        data,
    };
    win.emit("notify:show", payload).map_err(|e| e.to_string())?;

    // 先按当前高度摆好位置再显示，避免在高处闪一下再跳
    let h = win
        .outer_size()
        .map(|s| s.height as f64 / win.scale_factor().unwrap_or(1.0))
        .unwrap_or(180.0);
    if let Some((x, y)) = notify_popup_position(&win, h) {
        let _ = win.set_position(LogicalPosition::new(x, y));
    }
    win.show().map_err(|e| e.to_string())?;
    Ok(())
}

/// 卡片内容高度变化 → 同步窗口尺寸并重新贴住右下角（底边固定不动）。
#[tauri::command]
fn notify_popup_resize(app: tauri::AppHandle, height: f64) {
    let Some(win) = app.get_webview_window(NOTIFY_POPUP_LABEL) else {
        return;
    };
    let h = height.clamp(60.0, 2000.0);
    let _ = win.set_size(LogicalSize::new(NOTIFY_POPUP_WIDTH, h));
    if let Some((x, y)) = notify_popup_position(&win, h) {
        let _ = win.set_position(LogicalPosition::new(x, y));
    }
}

/// 卡片全部关完 → 收起窗口（进程仍在托盘运行，主窗口不受影响）。
#[tauri::command]
fn notify_popup_hide(app: tauri::AppHandle) {
    if let Some(win) = app.get_webview_window(NOTIFY_POPUP_LABEL) {
        let _ = win.hide();
    }
}

/// 卡片按钮点击：
/// - view：唤起并聚焦主窗口，再让前端按 id 做路由跳转（复用现有链路）
/// - 其它（忽略 / 关闭）：什么都不做，卡片由前端自己移除
#[tauri::command]
fn notify_popup_action(app: tauri::AppHandle, id: Option<i32>, action: String) {
    if action != "view" {
        eprintln!("[notify-popup] 忽略通知 id={id:?}");
        return;
    }
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
    }
    let payload = NotificationAction {
        id: id.map(|i| i as u32),
    };
    let _ = app.emit("notification:action", payload);
}

/// 由前端调用的自定义命令：在屏幕右下角弹出自绘通知卡片。
/// 前端仍是原来的 `invoke('notify', {title, body, id})`，壳内部换实现即可。
/// `id` 为可选的通知标识，前端用它回查「点击后跳转的路由」。
#[tauri::command]
fn notify(
    app: tauri::AppHandle,
    title: String,
    body: Option<String>,
    id: Option<i32>,
    data: Option<serde_json::Value>,
) -> Result<(), String> {
    eprintln!(
        "[notify] 收到前端通知请求 title={title:?} body={:?} id={id:?} data={:?}",
        body.as_deref().unwrap_or(""),
        data.as_ref().map(|v| v.to_string()).unwrap_or_default()
    );
    show_notify_popup(&app, title, body.unwrap_or_default(), id, data)
}

/// 通知点击动作事件载荷，前端据此恢复窗口并跳转路由。
/// Linux 路径通过 notify-rust 的 wait_for_action 回调 emit 此事件。
#[derive(Clone, serde::Serialize)]
#[allow(dead_code)]
struct NotificationAction {
    id: Option<u32>,
}

/// 更新进度事件载荷，发给「下载进度」小窗（update_progress）。
#[derive(Clone, serde::Serialize)]
struct UpdateProgress {
    /// 已下载字节数
    downloaded: u64,
    /// 总字节数（服务器可能不给 Content-Length，此时为 None）
    total: Option<u64>,
    /// 状态：start / downloading / installing / done / error
    status: String,
    /// error 状态时的错误描述
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

/// 本地路径打不开时，区分「挂载盘没挂」还是「文件确实不在本地」。
///
/// `Path::exists()` 会把权限、IO、网络错误统统吞成 `false` —— 于是「P: 没挂上」
/// 「MinIO 抖了一下」「文件真的不在」三种情况长得一模一样，前端只能笼统地报
/// 一句「P: 未就绪」。连盘根都读不到就只可能是没挂载；盘根在却找不到文件，
/// 才是文件本身的问题。分清这两句，员工才知道该重启挂载还是该等同步。
fn local_path_missing_reason(local_path: &str) -> String {
    let path = std::path::Path::new(local_path);
    // 祖先链的最后一项就是盘根（`P:\`）
    let root = path.ancestors().last().unwrap_or(path);
    if !root.exists() {
        format!(
            "挂载盘 {} 未就绪（盘没挂上，挂载服务可能停了）: {local_path}",
            root.display()
        )
    } else {
        format!("文件不在本地挂载盘上（可能还没同步到 P:\\）: {local_path}")
    }
}

/// 由前端调用的自定义命令：在 Windows 资源管理器中打开本地挂载盘（P:\）的
/// 对应文件夹并选中文件。配合员工端 rclone + WinFsp 挂载 MinIO 到 P:\ 使用。
///
/// `local_path` 期望是绝对路径，例如：
///   - 选中文件：`P:\Staff_Workspace\...\海报.ai` → explorer /select,"该路径"
///   - 打开文件夹：`P:\Staff_Workspace\...\客户文件夹` → 直接 explorer "该路径"
///
/// 返回值：
///   - `Ok("opened")` 成功启动 explorer
///   - `Err(msg)` 路径不存在 / 挂载盘未就绪 / 启动失败（前端据此回退到预览）
#[tauri::command]
fn open_local_folder(local_path: String) -> Result<String, String> {
    eprintln!("[open_local_folder] 收到本地路径 local_path={local_path:?}");

    // 1) 校验必须是绝对盘符路径（防注入/防穿越）
    if !local_path.contains(':') || local_path.len() < 3 {
        return Err(format!("非法本地路径: {local_path}"));
    }

    // 2) 校验路径存在 —— 盘没挂和文件不在分开报，前端才能给员工对症的话
    let path = std::path::Path::new(&local_path);
    if !path.exists() {
        let msg = local_path_missing_reason(&local_path);
        eprintln!("[open_local_folder] {msg}");
        return Err(msg);
    }

    // 3) 区分：文件 → /select 选中；目录 → 直接打开
    let (program, args) = if path.is_dir() {
        ("explorer.exe", vec![local_path.clone()])
    } else {
        // /select,"路径" —— 用逗号分隔参数，路径加引号，文件名含空格也安全
        ("explorer.exe", vec!["/select,".to_string(), local_path.clone()])
    };

    match std::process::Command::new(program)
        .args(&args)
        .spawn()
    {
        Ok(_) => {
            eprintln!("[open_local_folder] 已在资源管理器中打开: {local_path}");
            Ok("opened".to_string())
        }
        Err(e) => {
            eprintln!("[open_local_folder] 启动 explorer 失败: {e}");
            Err(format!("打开资源管理器失败: {e}"))
        }
    }
}

/// 由前端调用的自定义命令：用**系统默认程序**打开本地挂载盘（P:\）上的文件。
///
/// 与 `open_local_folder` 的分工：那个是用资源管理器「选中」文件（车间要拿它
/// 去做本地编辑/另存），这个直接交给默认关联程序打开 —— 生产中心的预览按钮
/// 要的就是「直接打开 PDF」，不用先弹资源管理器再双击一层。
///
/// `local_path` 期望是绝对路径，例如 `P:\Staff_Workspace\...\定稿.pdf`。
///
/// 返回值：
///   - `Ok("opened")` 成功拉起默认程序
///   - `Err(msg)` 路径非法 / 不存在（P:\ 未挂载）/ 启动失败（前端据此回退网页预览）
#[tauri::command]
fn open_local_file(local_path: String) -> Result<String, String> {
    eprintln!("[open_local_file] 收到本地路径 local_path={local_path:?}");

    // 1) 校验必须是绝对盘符路径（防把非法串拼进系统调用）
    if !local_path.contains(':') || local_path.len() < 3 {
        return Err(format!("非法本地路径: {local_path}"));
    }

    // 2) 校验路径存在 —— 盘没挂和文件不在分开报，前端才能给员工对症的话
    let path = std::path::Path::new(&local_path);
    if !path.exists() {
        let msg = local_path_missing_reason(&local_path);
        eprintln!("[open_local_file] {msg}");
        return Err(msg);
    }

    // 3) 交给系统默认关联程序打开。
    //
    // Windows 上走 ShellExecuteW，不用 `cmd /C start`：后者把路径丢给 cmd 后立刻
    // 返回，真正打开失败（系统没关联程序、文件被别家占用、ShellExecute 不认这个路径）
    // 全被吞掉，前端拿到 Ok 就不回退网页预览 —— 员工看到的就是「点了没反应」。
    // ShellExecuteW 直接返回结果码（> 32 才算成功），顺带绕开 cmd 的命令行解析与代码页。
    #[cfg(target_os = "windows")]
    let launched: Result<String, String> = {
        use windows::core::PCWSTR;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let to_wide = |s: &str| -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        };
        let verb = to_wide("open");
        let file = to_wide(&local_path);
        // SAFETY: 两个字符串都是 NUL 结尾的 UTF-16；窗口句柄/参数/工作目录传 null。
        let rc = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(file.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        // HINSTANCE <= 32 即失败，取值是 SE_ERR_* 错误码
        let code = rc.0 as isize;
        if code > 32 {
            Ok("opened".to_string())
        } else {
            Err(match code {
                0 | 8 => "系统内存不足".to_string(),
                2 => "文件不存在".to_string(),
                3 => "路径不存在".to_string(),
                5 => "没有访问权限".to_string(),
                26 => "文件被其他程序占用".to_string(),
                27 | 31 => "系统里没有能打开这类文件的程序".to_string(),
                28 | 29 | 30 => "系统关联程序无响应".to_string(),
                32 => "系统组件缺失".to_string(),
                other => format!("系统错误码 {other}"),
            })
        }
    };
    #[cfg(target_os = "macos")]
    let launched: Result<String, String> = std::process::Command::new("open")
        .arg(&local_path)
        .spawn()
        .map(|_| "opened".to_string())
        .map_err(|e| format!("启动默认程序失败: {e}"));
    #[cfg(all(unix, not(target_os = "macos")))]
    let launched: Result<String, String> = std::process::Command::new("xdg-open")
        .arg(&local_path)
        .spawn()
        .map(|_| "opened".to_string())
        .map_err(|e| format!("启动默认程序失败: {e}"));

    match launched {
        Ok(v) => {
            eprintln!("[open_local_file] 已用默认程序打开: {local_path}");
            Ok(v)
        }
        Err(e) => {
            eprintln!("[open_local_file] 打开失败: {e} —— {local_path}");
            Err(format!("{e}: {local_path}"))
        }
    }
}

/// 返回当前应用版本号（如 "0.3.1"），前端用于升级检查对比
#[tauri::command]
fn get_app_version(app: tauri::AppHandle) -> String {
    app.package_info().version.to_string()
}

/// 托盘闪烁的定时器句柄 + 两种图标（原图 / 高亮图）。
/// 用 OnceLock 存：`set_taskbar_badge` 可能被反复调用，闪烁线程只能有一条。
static TRAY_FLASH: OnceLock<Mutex<Option<TrayFlashState>>> = OnceLock::new();

struct TrayFlashState {
    /// 停止标志：置 true 后闪烁线程下一轮退出
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// 生成一张与原图同尺寸的**全透明**图标（alpha=0）。
/// 闪烁时与原图交替，视觉上就是图标「亮一下、灭一下」，
/// 跟微信最小化到托盘收到消息时那样。
fn blank_icon(width: u32, height: u32) -> Vec<u8> {
    vec![0u8; (width as usize) * (height as usize) * 4]
}

/// 设置托盘/任务栏提醒：**托盘图标闪烁（原图 ↔ 透明，一亮一灭）** +
/// 任务栏按钮闪烁 + 悬停提示文字（待处理数量）。
///
/// 前端只在「拼版岗位 / 管理员」这两个岗位上调（且数量变化时才调），
/// 其它岗位永不调用，所以不会出现「所有岗位的 exe 都闪」。
///
/// - `count > 0`：托盘图标开始一闪一闪（像微信最小化后收到消息那样），同时主窗口
///   请求用户注意（Windows 上 = 闪任务栏按钮，直到点开窗口），tooltip 设成 `msg`
///   （如「芃麦印刷 · 3 个待拼版」）。
/// - `count == 0`：停止闪烁、图标还原、移除 attention、tooltip 还原。
#[tauri::command]
fn set_taskbar_badge(
    app: tauri::AppHandle,
    count: i64,
    msg: Option<String>,
) -> Result<(), String> {
    let tray_msg = msg
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "芃麦印刷".to_string());

    let tray = app.tray_by_id("main");
    if let Some(t) = tray.as_ref() {
        let _ = t.set_tooltip(Some(&tray_msg));
    }

    // 主窗口用户注意（Windows 下闪任务栏按钮到窗口获得焦点）。
    if let Some(win) = app.get_webview_window("main") {
        let attention = if count > 0 {
            Some(tauri::UserAttentionType::Critical)
        } else {
            None
        };
        let _ = win.request_user_attention(attention);
    }

    let slot = TRAY_FLASH.get_or_init(|| Mutex::new(None));

    let Some(tray) = tray else {
        // 没有托盘图标（理论上不会）：至少把旧的闪烁线程停掉
        if let Ok(mut guard) = slot.lock() {
            if let Some(state) = guard.take() {
                state.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        return Ok(());
    };

    // 先停掉正在跑的闪烁线程
    if let Ok(mut guard) = slot.lock() {
        if let Some(state) = guard.take() {
            state.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    if count <= 0 {
        // 停闪 + 图标还原
        if let Some(icon) = app.default_window_icon().cloned() {
            let _ = tray.set_icon(Some(icon));
        }
        return Ok(());
    }

    // count > 0：启动闪烁。原图 ↔ 全透明交替（一亮一灭）。
    let Some(base) = app.default_window_icon().cloned() else {
        return Ok(());
    };
    let (w, h) = (base.width(), base.height());
    let base_img: Image<'static> = Image::new_owned(base.rgba().to_vec(), w, h);
    let blank_img: Image<'static> = Image::new_owned(blank_icon(w, h), w, h);

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_thread = stop.clone();
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(TrayFlashState { stop: stop.clone() });
    }
    // 用普通线程跑闪烁循环：TrayIcon 的方法内部派发到主线程，本身与调用线程无关，
    // 所以不需要 async 运行时；500ms 一跳，原图 ↔ 透明交替（跟微信闪烁节奏接近）。
    std::thread::spawn(move || {
        use std::sync::atomic::Ordering;
        let mut on = true;
        while !stop_thread.load(Ordering::SeqCst) {
            let icon = if on { base_img.clone() } else { blank_img.clone() };
            let _ = tray.set_icon(Some(icon));
            on = !on;
            std::thread::sleep(Duration::from_millis(500));
        }
        // 退出前还原成原图
        let _ = tray.set_icon(Some(base_img));
    });

    Ok(())
}

/// 返回鼠标在屏幕上的物理坐标（Windows）。
///
/// 桌宠用它判断「鼠标离我近不近」：靠近就把眼睛和头转过去看鼠标，
/// 走远了恢复正前方。网页自己只能在指针进入桌宠窗口时拿到坐标，
/// 鼠标在窗口外的桌面上晃时是拿不到的，所以这个能力必须放在壳里。
#[tauri::command]
fn get_cursor_pos() -> Result<(f64, f64), String> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

        let mut point = POINT::default();
        // SAFETY: point 是栈上有效内存，GetCursorPos 只往里写坐标。
        unsafe { GetCursorPos(&mut point).map_err(|e| e.to_string())?; }
        return Ok((point.x as f64, point.y as f64));
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("get_cursor_pos 仅支持 Windows".to_string())
    }
}

/// 检查是否有新版本。
/// `manual`：托盘手动触发时，无更新/失败会弹提示；启动自动与后台定时检测失败一律静默
/// （可能临时没网，不打扰使用）。
/// `periodic`：后台每 UPDATE_CHECK_INTERVAL 定时检测——发现新版发一条系统通知（用户点击才更新），
///             同一版本隔 UPDATE_REMIND_INTERVAL 才会再提醒一次。
async fn check_for_updates(app: tauri::AppHandle, manual: bool, periodic: bool) {
    eprintln!("[update] 检查更新 manual={manual} periodic={periodic}");
    let result = match app.updater() {
        Ok(updater) => updater.check().await.map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    match result {
        Ok(Some(update)) => {
            let version = update.version.clone();
            eprintln!(
                "[update] 发现新版本 v{version}（当前 v{}）",
                update.current_version
            );
            if periodic {
                // 后台定时：发通知提醒，点击通知才开始下载更新
                if update_remind_due(&version) {
                    notify_update_available(app, update);
                } else {
                    eprintln!("[update] v{version} 刚提醒过，跳过");
                }
            } else {
                update_remind_due(&version);
                prompt_update(app, update);
            }
        }
        Ok(None) => {
            eprintln!("[update] 已是最新版本");
            if manual {
                let _ = app
                    .dialog()
                    .message("当前已是最新版本。")
                    .title("检查更新")
                    .buttons(MessageDialogButtons::Ok)
                    .show(|_| {});
            }
        }
        Err(e) => {
            eprintln!("[update] 检查更新失败: {e}");
            if manual {
                let _ = app
                    .dialog()
                    .message(format!("检查更新失败：{e}\n请确认网络连接或稍后重试。"))
                    .title("检查更新")
                    .buttons(MessageDialogButtons::Ok)
                    .show(|_| {});
            }
        }
    }
}

/// 现在是该给这个版本发提醒的时候吗？
///
/// `true` = 发（并记下时间）；同一版本要等 UPDATE_REMIND_INTERVAL 之后才再次放行，
/// 换了新版本号立即放行。这样员工错过/划掉一条通知后，过一阵还能再看到一次。
fn update_remind_due(version: &str) -> bool {
    static NOTIFIED: OnceLock<Mutex<Option<(String, Instant)>>> = OnceLock::new();
    let mut guard = NOTIFIED
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap();
    let now = Instant::now();
    let due = match guard.as_ref() {
        Some((v, at)) => v != version || now.duration_since(*at) >= UPDATE_REMIND_INTERVAL,
        None => true,
    };
    if due {
        *guard = Some((version.to_string(), now));
    }
    due
}

/// 下载/安装是否已经有一个在跑（见 update_download_begin）。
static DOWNLOADING: OnceLock<Mutex<bool>> = OnceLock::new();

/// 标记「开始下载更新」。返回 false = 已经有一个在跑，调用方放弃本次触发。
///
/// 重提醒会把同一个版本的通知弹多条（见 update_remind_due），员工可能每条都点一下，
/// 这里挡掉并发下载 —— 否则两个安装器会同时被拉起。
fn update_download_begin() -> bool {
    let mut running = DOWNLOADING.get_or_init(|| Mutex::new(false)).lock().unwrap();
    if *running {
        false
    } else {
        *running = true;
        true
    }
}

/// 放掉上面的标记。下载失败时调用，好让员工再点一次通知重试。
fn update_download_end() {
    if let Some(running) = DOWNLOADING.get() {
        if let Ok(mut running) = running.lock() {
            *running = false;
        }
    }
}

/// 后台定时检测发现新版：发一条系统通知提醒，点击通知才开始更新（Windows/Linux）。
/// macOS 的点击回调未接入，退化为直接弹确认框。
fn notify_update_available(app: tauri::AppHandle, update: tauri_plugin_updater::Update) {
    let version = update.version.clone();
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        use notify_rust::Notification;
        let mut n = Notification::new();
        n.summary(&format!("发现新版本 v{version}"))
            .body("点击立即更新（将自动下载并重启）")
            .appname("pengmaitw");
        match n.show() {
            Ok(handle) => {
                eprintln!("[update] 已发送「发现新版本 v{version}」通知");
                let app2 = app.clone();
                let ver = version;
                std::thread::spawn(move || {
                    // 点击后只触发一次（pending.take），避免重复点击重复下载
                    let mut pending = Some(update);
                    handle.wait_for_action(move |action: &str| {
                        if action != "__closed" {
                            if let Some(u) = pending.take() {
                                eprintln!("[update] 用户点击更新通知，开始下载 v{ver}");
                                let app3 = app2.clone();
                                let _ = app2.run_on_main_thread(move || {
                                    download_update(app3, u);
                                });
                            }
                        }
                    });
                });
            }
            Err(e) => {
                eprintln!("[update] 更新提醒通知发送失败: {e}");
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        prompt_update(app, update);
    }
}

/// 弹确认框；确认后异步下载并安装（Windows 由 NSIS 安装器自动重启新版本）。
fn prompt_update(app: tauri::AppHandle, update: tauri_plugin_updater::Update) {
    let version = update.version.clone();
    let current = update.current_version.clone();
    let app2 = app.clone();
    let _ = app
        .dialog()
        .message(format!(
            "检测到新版本 v{version}（当前 v{current}）。\n\n点击「立即更新」将自动下载并安装，完成后应用会自动重启。"
        ))
        .title("发现新版本")
        .buttons(MessageDialogButtons::OkCancelCustom(
            "立即更新".to_string(),
            "稍后".to_string(),
        ))
        .show(move |ok| {
            if ok {
                download_update(app2, update);
            } else {
                eprintln!("[update] 用户选择稍后更新");
            }
        });
}

/// 用户确认后：弹出「下载进度」小窗，后台下载，完成后自动进入安装。
/// Windows：安装由 NSIS 被动模式接管（自带安装进度），装完自动重启；
/// macOS/Linux：装完后自行拉起新版本再退出本进程。
fn download_update(app: tauri::AppHandle, update: tauri_plugin_updater::Update) {
    // 多条「发现新版本」通知被依次点到时，只放一个下载进来
    if !update_download_begin() {
        eprintln!("[update] 已有更新正在下载，忽略这次重复触发");
        return;
    }
    let version = update.version.clone();
    eprintln!("[update] 开始下载并安装 v{version} …");

    // 下载进度小窗（加载本地 update-progress.html，纯静态页，通过事件收进度）
    if let Err(e) = tauri::WebviewWindowBuilder::new(
        &app,
        "update_progress",
        tauri::WebviewUrl::App("update-progress.html".into()),
    )
    .title("正在更新")
    .inner_size(460.0, 160.0)
    .resizable(false)
    .center()
    .build()
    {
        eprintln!("[update] 进度窗创建失败（将静默下载）: {e}");
    }

    tauri::async_runtime::spawn(async move {
        let emitter = app.clone();
        let _ = emitter.emit(
            "update:progress",
            UpdateProgress {
                downloaded: 0,
                total: None,
                status: "start".into(),
                message: None,
            },
        );

        // 进度回调（每约 256KiB 发一次，避免高频事件刷屏）
        let emitter_prog = emitter.clone();
        let mut acc: u64 = 0;
        let mut last_sent: u64 = 0;
        let on_chunk = move |downloaded: usize, total: Option<u64>| {
            acc += downloaded as u64;
            if acc >= last_sent + 262_144 {
                last_sent = acc;
                let _ = emitter_prog.emit(
                    "update:progress",
                    UpdateProgress {
                        downloaded: acc,
                        total,
                        status: "downloading".into(),
                        message: None,
                    },
                );
            }
        };
        // 下载完成（进入安装阶段）
        let emitter_done = emitter.clone();
        let on_finish = move || {
            let _ = emitter_done.emit(
                "update:progress",
                UpdateProgress {
                    downloaded: 0,
                    total: None,
                    status: "installing".into(),
                    message: None,
                },
            );
        };

        let result = update
            .download_and_install(on_chunk, on_finish)
            .await;
        match result {
            Ok(_) => {
                let _ = emitter.emit(
                    "update:progress",
                    UpdateProgress {
                        downloaded: 0,
                        total: None,
                        status: "done".into(),
                        message: None,
                    },
                );
                eprintln!("[update] 安装完成。");
                // Windows 下 download_and_install 内部会启动 NSIS 安装器并 exit(0)，
                // 不会执行到这里；macOS/Linux 装完后需要自行重启到新版本。
                #[cfg(not(target_os = "windows"))]
                {
                    if let Ok(exe) = std::env::current_exe() {
                        let _ = std::process::Command::new(exe).spawn();
                    }
                }
                std::process::exit(0);
            }
            Err(e) => {
                // 放掉标记，员工还能再点一次通知重试（不然得重启壳）
                update_download_end();
                let msg = format!("下载/安装失败：{e}");
                eprintln!("[update] {msg}");
                let _ = emitter.emit(
                    "update:progress",
                    UpdateProgress {
                        downloaded: 0,
                        total: None,
                        status: "error".into(),
                        message: Some(msg.clone()),
                    },
                );
                let _ = emitter
                    .dialog()
                    .message(&msg)
                    .title("更新失败")
                    .show(|_| {});
            }
        }
    });
}

/// 发送【系统】通知（Windows toast）。
///
/// 目前 notify 命令已改为弹自绘卡片（见 show_notify_popup），本函数保留备用：
/// 系统通知的优势是能进 Windows 通知中心，人不在电脑前时回来还能看到。
/// 若以后想恢复「前台弹卡片 / 后台发系统通知」的双通道，直接重新调用它即可。
///
/// Linux / Windows：走 notify-rust 并阻塞等待点击动作，回调中直接恢复窗口 +
/// emit notification:action 事件给前端做路由跳转。这样可以绕开
/// tauri-plugin-notification 在 Linux 桌面端丢弃 NotificationHandle、
/// 以及在 Windows 上 COM 激活注册可能失败导致 onAction 不触发的问题。
/// macOS：走 tauri-plugin-notification（该平台行为稳定）。
#[allow(dead_code)]
fn send_notification(
    app: &tauri::AppHandle,
    title: String,
    body: String,
    id: Option<i32>,
) -> Result<(), String> {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        use notify_rust::Notification;
        let mut n = Notification::new();
        // appname 必须与进程级 AUMID 一致：不一致时 Windows 找不到归属，
        // 通知上的应用名与图标会掉成空白/默认值。
        n.summary(&title).body(&body).appname(APP_ID);
        if let Some(id) = id {
            n.id(id as u32);
        }
        // 两个按钮：查看订单 / 忽略。identifier 会在点击时回传，
        // 由下方 wait_for_action 区分（ignore 只关通知、不跳转）。
        n.action(ACTION_VIEW, "查看订单");
        n.action(ACTION_IGNORE, "忽略");
        match n.show() {
            Ok(handle) => {
                let app2 = app.clone();
                let id_for_emit = id;
                std::thread::spawn(move || {
                    eprintln!("[notify] 等待通知点击（wait_for_action）...");
                    handle.wait_for_action(move |action: &str| {
                        eprintln!("[notify] 收到点击动作 action={action:?}");
                        // "__closed" = 用户直接关掉通知；"ignore" = 点了「忽略」按钮。
                        // 两者都只关通知：不恢复窗口、不跳转路由。
                        if action != "__closed" && action != ACTION_IGNORE {
                            // 窗口操作必须在主线程执行（Windows 下跨线程
                            // ShowWindow/SetForegroundWindow 对隐藏窗口无效）
                            let app3 = app2.clone();
                            let _ = app2.run_on_main_thread(move || {
                                if let Some(window) = app3.get_webview_window("main") {
                                    let _ = window.show();
                                    let _ = window.unminimize();
                                    let _ = window.set_focus();
                                    eprintln!("[notify] 窗口已恢复（主线程）");
                                } else {
                                    eprintln!("[notify] 未找到 main 窗口！");
                                }
                            });
                            // 通知前端点击动作，让前端做路由跳转
                            let payload = NotificationAction {
                                id: id_for_emit.map(|i| i as u32),
                            };
                            match app2.emit("notification:action", payload) {
                                Ok(_) => eprintln!("[notify] notification:action 事件已发出"),
                                Err(e) => eprintln!("[notify] 事件发送失败：{e}"),
                            }
                        } else {
                            eprintln!("[notify] 通知被关闭/忽略");
                        }
                    });
                });
                eprintln!("[notify] 通知已发送（notify-rust）title={title:?} id={id:?}");
                Ok(())
            }
            Err(e) => {
                eprintln!("[notify] 通知发送失败：{e}");
                Err(format!("发送通知失败: {e}"))
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        eprintln!("[notify] macOS 发送通知 title={title:?} body={body:?} id={id:?}");
        let mut builder = app
            .notification()
            .builder()
            .title(&title)
            .body(&body);
        if let Some(ref id_val) = id {
            builder = builder.id(*id_val);
        }
        match builder.show() {
            Ok(_) => {
                eprintln!("[notify] macOS 通知已成功发送");
                Ok(())
            }
            Err(e) => {
                eprintln!("[notify] macOS 通知发送失败：{e}");
                Err(e.to_string())
            }
        }
    }
}

/// 全局键盘监听：捕获扫码枪输入（即使窗口失焦/后台运行也能收到）。
/// 识别规则与前端一致：连续字符间隔 <80ms 视为扫码枪，Enter 结束一条。
/// 识别到完整条码后 emit `scan:code` 事件给前端处理。
fn start_scan_listener(app: tauri::AppHandle) {
    std::thread::spawn(move || {
        let mut buf = String::new();
        let mut last = Instant::now();
        // 桌宠打字/点击反应：全局输入节流后推给前端（BongoCat 的核心玩法）
        let mut last_pet = Instant::now() - Duration::from_secs(1);

        if let Err(e) = listen(move |event: Event| {
            match event.event_type {
                EventType::KeyPress(Key::Return) => {
                    let now = Instant::now();
                    if now.duration_since(last_pet) >= Duration::from_millis(90) {
                        last_pet = now;
                        let _ = app.emit("pet:activity", "key");
                    }
                    let code = buf.trim().to_string();
                    buf.clear();
                    if !code.is_empty() {
                        let _ = app.emit("scan:code", code);
                    }
                }
                EventType::ButtonPress(_) => {
                    let now = Instant::now();
                    if now.duration_since(last_pet) >= Duration::from_millis(90) {
                        last_pet = now;
                        let _ = app.emit("pet:activity", "click");
                    }
                }
                EventType::KeyPress(_) => {
                    let now = Instant::now();
                    if now.duration_since(last_pet) >= Duration::from_millis(90) {
                        last_pet = now;
                        let _ = app.emit("pet:activity", "key");
                    }
                    // event.name 是 OS 解释后的字符（尊重大小写/键盘布局），
                    // 只累积单个可打印字符（数字/字母/常用符号）。
                    if let Some(name) = event.name {
                        if name.chars().count() == 1 {
                            let now = Instant::now();
                            let fast = now.duration_since(last).as_millis() < 80;
                            last = now;
                            if fast {
                                buf.push_str(&name);
                            } else {
                                // 慢速输入：视为普通打字，重新开始
                                buf.clear();
                                buf.push_str(&name);
                            }
                        }
                    }
                }
                _ => {}
            }
        }) {
            eprintln!("[scan] 全局键盘监听启动失败: {e:?}");
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
/// 前端把要保存的文件字节递过来：弹「另存为」对话框 → 写盘。
///
/// 为什么不让页面直接 `<a download>`：
/// 主窗口装了 `.on_download(|_, _| true)`，而 wry 收到 true 之后会
/// `args.SetHandled(true)` **接管**这次下载 —— 后果是 WebView2 自带的下载气泡
/// 被完全抑制，保存路径沿用 WebView2 推出来的默认 ResultFilePath。
/// 而页面里全站下载都是 `blob:` URL（既没有文件名也没有目录），推不出合法路径，
/// 于是写盘失败且**零提示**。所以改由前端把字节交过来，这里给它一个正经的保存框。
///
/// 返回 `true` = 已保存；`false` = 用户在对话框里点了取消。
/// ⚠️ 必须是 `async fn`。
///
/// Tauri 的**同步**命令跑在主线程上，而在主线程调用 `blocking_save_file()`
/// 会和事件循环死锁 —— 插件文档明确写了不要在 main-thread context 用它，
/// 它自己给的示例也是 `async fn`。写成同步 `fn` 的后果不是报错弹窗，
/// 而是命令静默失败，被前端的 catch 兜住退回 `<a download>`，
/// 文件静静落进默认下载夹、不弹任何保存框。
#[tauri::command]
async fn save_bytes(app: tauri::AppHandle, filename: String, contents: Vec<u8>) -> Result<bool, String> {
    let Some(file_path) = app
        .dialog()
        .file()
        .set_file_name(&filename)
        .blocking_save_file()
    else {
        return Ok(false); // 用户取消
    };
    let path = file_path.into_path().map_err(|e| e.to_string())?;
    std::fs::write(&path, contents).map_err(|e| format!("写入 {} 失败: {e}", path.display()))?;
    Ok(true)
}

/// 桌宠处理完文件后直接放到桌面（不弹保存框）。
#[tauri::command]
async fn save_to_desktop(
    app: tauri::AppHandle,
    filename: String,
    contents: Vec<u8>,
) -> Result<String, String> {
    let dir = app.path().desktop_dir().map_err(|e| e.to_string())?;
    let safe: String = filename
        .chars()
        .map(|c| if "\\/:*?\"<>|".contains(c) { '_' } else { c })
        .collect();
    let name = if safe.trim().is_empty() { "小麦文件.pdf".to_string() } else { safe };
    let path = dir.join(name);
    std::fs::write(&path, contents).map_err(|e| format!("写入 {} 失败: {e}", path.display()))?;
    Ok(path.to_string_lossy().to_string())
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            notify,
            open_local_folder,
            open_local_file,
            get_app_version,
            get_cursor_pos,
            notify_popup_resize,
            notify_popup_hide,
            notify_popup_action,
            save_bytes,
            save_to_desktop,
            set_taskbar_badge
        ])
        .on_window_event(|window, event| {
            // 拦截主窗口关闭：弹原生对话框，询问「后台挂起」或「退出程序」
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    // 阻止默认关闭行为
                    api.prevent_close();
                    let window = window.clone();
                    let app = window.app_handle().clone();
                    window
                        .dialog()
                        .message("关闭后程序将最小化到系统托盘后台运行，仍可接收系统通知。你也可以选择退出程序。")
                        .title("是否后台挂起？")
                        .buttons(MessageDialogButtons::OkCancelCustom(
                            "后台挂起".to_string(),
                            "退出程序".to_string(),
                        ))
                        .show(move |answer| {
                            if answer {
                                // 后台挂起：隐藏窗口到托盘，进程继续运行
                                let _ = window.hide();
                            } else {
                                // 退出程序
                                app.exit(0);
                            }
                        });
                }
            }
        })
        .setup(|app| {
            // 进程级 AppUserModelID 已在 main.rs 中设置（早于插件初始化），
            // tauri-plugin-notification 的 Windows COM 激活器将使用正确的 AUMID
            // 进行注册，确保 Toast 通知点击能正确回传到本进程。

            // 启动时清理 WebView2 的 HTTP 缓存，避免加载失败响应(404)被缓存导致白屏。
            // 必须在创建窗口(WebView)之前执行，否则目录被占用删不掉。
            //
            // ⚠️ 只能删「纯缓存」子目录：EBWebView 整个目录里同时放着
            // Default/Local Storage（登录态 auth_state 就存这里）、IndexedDB、
            // Network/Cookies 等持久数据。以前是整个目录 remove_dir_all，
            // 结果每次启动都把登录态一起清掉——登录页默认勾选的
            // 「记住登录（30 天）」因此从未真正生效过，每次开机都要重新登录。
            if let Ok(appdata) = std::env::var("LOCALAPPDATA") {
                let webview_dir = std::path::Path::new(&appdata)
                    .join("com.dev.pengmaitw")
                    .join("EBWebView");
                // 这些目录删掉只会让下次加载慢一点，不会丢任何用户数据
                const CACHE_SUBDIRS: [&str; 3] = [
                    "Default/Cache",
                    "Default/Code Cache",
                    "Default/GPUCache",
                ];
                for sub in CACHE_SUBDIRS {
                    let dir = webview_dir.join(sub);
                    if dir.exists() {
                        let _ = std::fs::remove_dir_all(&dir);
                    }
                }
            }

            // 创建主窗口（加载业务页面）。
            // 默认加载线上地址；本地联调时可用环境变量指定本地前端：
            //   PENGMAI_FRONTEND_URL=http://localhost:5000 pnpm tauri dev
            let frontend_url = std::env::var("PENGMAI_FRONTEND_URL")
                .unwrap_or_else(|_| "https://fanmai.synology.me:8007".to_string());
            // 主窗口的 app handle，供 on_new_window 闭包创建子窗口用
            let app_handle = app.handle().clone();
            // 窗口标题固定为「芃麦印刷-版本号」，忽略远程页面的 document.title
            let app_version = app.package_info().version.to_string();
            let main_window_title = format!("芃麦印刷-{app_version}");
            tauri::WebviewWindowBuilder::new(
                app,
                "main",
                tauri::WebviewUrl::External(frontend_url.parse().unwrap()),
            )
            .title(main_window_title.clone())
            .inner_size(1200.0, 800.0)
            // 打开即最大化：员工电脑普遍 1080p/2K，1200×800 默认窗口太小，
            // 每次都要手动点最大化。inner_size 仍保留，作为还原后的窗口大小。
            .maximized(true)
            /*
             * 关掉 Tauri 自己的拖放接管。
             *
             * Windows 上 WebView2 的 drag-drop handler 默认由 Tauri 注册，系统拖进来的文件
             * 会被壳截走，网页侧根本收不到 HTML5 的 drop 事件 —— 表现就是「从资源管理器
             * 拖文件进页面没反应」（客户批次单上传、文件区上传都中招）。官方注释写明：
             * 要在前端用 HTML5 drag and drop，Windows 上必须禁用这个 handler。
             * 页面内自己的拖拽（react-dnd 等）不受影响；壳也没有用到 onDragDropEvent。
             */
            .disable_drag_drop_handler()
            /*
             * 禁掉 WebView2 的右键菜单。
             *
             * 壳里弹出来的是浏览器菜单（刷新 / 另存为 / 检查 / 打印…）—— 那是浏览器的东西，
             * 出现在桌面程序里就像"没做完的网页"。对远程页面同样生效。
             *
             * 必须挂在 window 的冒泡阶段，不能挂 document 捕获：页面用 Radix 渲染自定义右键菜单，
             * Radix 的事件处理器会检查 defaultPrevented，只要在它之前被 preventDefault 就整段跳过，
             * 表现就是「右键没反应」。window 冒泡阶段晚于 React 的 document 处理器，两件事互不影响。
             *
             * 只管主窗口。预览/工作单那些子窗口是看 PDF 的，右键的「打印 / 另存为」在那儿有用。
             */
            .initialization_script(
                "window.addEventListener('contextmenu', function (e) { e.preventDefault(); }, false);",
            )
            // 远程页面改 document.title 会试图覆盖标题，这里一律改回固定标题
            .on_document_title_changed({
                let fixed = main_window_title.clone();
                move |window, _title| {
                    let _ = window.set_title(&fixed);
                }
            })
            // window.open 在应用内新开窗口（预览/工作单等），不弹系统浏览器
            .on_new_window(move |url, features| {
                let handle = app_handle.clone();
                // window.open('') 打开空白窗口供前端 document.write（工作单场景）
                let target = if url.as_str().is_empty() || url.as_str() == "about:blank" {
                    "about:blank".to_string()
                } else {
                    url.to_string()
                };
                let label = format!(
                    "window_{}",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis()
                );
                let window = tauri::WebviewWindowBuilder::new(
                    &handle,
                    &label,
                    tauri::WebviewUrl::External(target.parse().unwrap()),
                )
                .title(url.as_str())
                .window_features(features)
                .on_document_title_changed(|window, title| {
                    let _ = window.set_title(&title);
                })
                .build();
                match window {
                    Ok(w) => tauri::webview::NewWindowResponse::Create { window: w },
                    Err(_) => tauri::webview::NewWindowResponse::Deny,
                }
            })
            // 放行下载（WebView2 默认弹保存对话框）
            .on_download(|_webview, _event| true)
            .build()?;

            // 系统托盘菜单：左键点击恢复主界面，右键弹出菜单
            let show_i = MenuItem::with_id(app, "show", "显示主界面", true, None::<&str>)?;
            let pet_i = MenuItem::with_id(app, "pet", "显示/隐藏桌宠", true, None::<&str>)?;
            let update_i = MenuItem::with_id(app, "update", "检查更新…", true, None::<&str>)?;
            let quit_i = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_i, &pet_i, &update_i, &quit_i])?;

            // 显式给 id：set_taskbar_badge 用 tray_by_id("main") 改 tooltip 显示待处理数量
            let _tray = TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().unwrap().clone())
                .tooltip("芃麦印刷")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.unminimize();
                            let _ = window.set_focus();
                        }
                    }
                    "pet" => {
                        // 桌宠被她自己关掉后，这里再叫出来；还在就切换显示/隐藏
                        match app.get_webview_window("pet") {
                            Some(w) => {
                                if w.is_visible().unwrap_or(false) {
                                    let _ = w.hide();
                                } else {
                                    let _ = w.show();
                                    let _ = w.set_focus();
                                }
                            }
                            None => {
                                let url = std::env::var("PENGMAI_FRONTEND_URL")
                                    .unwrap_or_else(|_| "https://fanmai.synology.me:8007".to_string());
                                let _ = create_pet_window(app, &url);
                            }
                        }
                    }
                    "update" => {
                        // 手动检查更新（有新版会弹确认框）
                        let app = app.clone();
                        tauri::async_runtime::spawn(async move {
                            check_for_updates(app, true, false).await;
                        });
                    }
                    "quit" => {
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    // 左键单击托盘图标 -> 显示并聚焦主窗口
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.unminimize();
                            let _ = window.set_focus();
                        }
                    }
                })
                .build(app)?;

            // 启动全局扫码监听（窗口后台/失焦也能扫）
            start_scan_listener(app.handle().clone());

            // 发布版更新检测：
            //   1) 启动约 8 秒后自动检查一次（有新版会弹确认框）
            //   2) 之后每 UPDATE_CHECK_INTERVAL 后台静默定时检测（有新版只发一次通知，点击才更新；失败不打扰）
            // debug 构建不做自动检查，需要时用托盘「检查更新…」手动触发。
            #[cfg(not(debug_assertions))]
            {
                let app_handle = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(8));
                    let app_startup = app_handle.clone();
                    tauri::async_runtime::spawn(async move {
                        check_for_updates(app_startup, false, false).await;
                    });
                    loop {
                        std::thread::sleep(UPDATE_CHECK_INTERVAL);
                        let app_tick = app_handle.clone();
                        tauri::async_runtime::spawn(async move {
                            check_for_updates(app_tick, false, true).await;
                        });
                    }
                });
            }

            // 预创建通知卡片窗口（隐藏状态）：等到第一次来通知才建的话，
            // WebView 初始化会让卡片延迟几百毫秒才出现；提前建好，通知来时
            // 直接 show() 就能秒出。
            let _ = ensure_notify_popup(app.handle());

            // 桌宠（AI小麦）：默认不自动弹出（托盘菜单「显示/隐藏桌宠」可随时叫出来）。
            // 需要开机就显示时设环境变量 PENGMAI_PET_ON_STARTUP=1。
            if std::env::var("PENGMAI_PET_ON_STARTUP").ok().as_deref() == Some("1") {
                let _ = create_pet_window(app.handle(), &frontend_url);
            }

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
