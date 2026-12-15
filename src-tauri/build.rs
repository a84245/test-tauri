fn main() {
    // 为应用自定义命令生成 ACL 权限，使其可在 capability 中被授权。
    // 关键：主窗口通过 WebviewUrl::External 加载「远程 URL」，
    // 远程内容默认无权访问任何 IPC/命令；必须显式为自定义命令生成权限，
    // 否则前端 invoke('notify') 会被 ACL 拒绝（notify not allowed. Plugin not found）。
    tauri_build::try_build(
        tauri_build::Attributes::new().app_manifest(
            tauri_build::AppManifest::new().commands(&[
                "notify",
                "open_local_folder",
                // 用默认程序直接打开挂载盘上的文件（生产中心预览按钮走这条）
                "open_local_file",
                "get_app_version",
                // 自绘通知卡片窗口（notify-popup.html）用到的三个命令
                "notify_popup_resize",
                "notify_popup_hide",
                "notify_popup_action",
                // 导出「另存为」：前端把文件字节递过来，这里弹保存框再落盘。
                // ⚠️ 新增命令要**同时**改两处，少任何一处都只在运行时才暴露：
                //   ① 这里 build.rs 的 commands 清单 —— 生成 allow-<cmd> 权限
                //   ② capabilities/default.json 的 permissions —— 把权限授给窗口
                "save_bytes",
                // 任务栏图标提醒：拼版岗位/管理员有单待处理时闪任务栏 + 悬停显示数量
                "set_taskbar_badge",
            ]),
        ),
    )
    .expect("failed to run tauri-build");
}
