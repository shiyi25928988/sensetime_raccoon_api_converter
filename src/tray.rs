//! Windows 系统托盘图标。
//!
//! 仅在 Windows 上编译，其它平台为 no-op。
//!
//! 交互：
//! - 左键单击 → 用系统默认浏览器打开管理面板；
//! - 右键单击 → 弹出菜单（打开管理面板 / 服务地址 / 打开日志目录 / 退出服务），
//!   菜单关闭后若不是「退出服务」则自动打开管理面板；
//! - 悬停提示与启动气泡通知里都带服务端口，方便确认后台服务跑在哪个端口。
//!
//! 实现说明：
//! - NOTIFYICONDATAW 按 Win32 真实布局自行声明（windows-sys 里的字符数组布局
//!   与真实结构不一致，直接用会让 Shell_NotifyIconW 读到错位的字段）；
//! - 图标文件先落地成临时 .ico，再交给 LoadImageW 解析，保证拿到的是 Windows
//!   自己认得的位图，而不是把整个 .ico 当资源塞给 CreateIconFromResourceEx
//!   （那样拿不到图标句柄，右下角就什么都没有）。

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// 托盘相关参数。
pub struct TrayOptions {
    /// 管理面板地址，例如 http://127.0.0.1:3066/admin
    pub panel_url: String,
    /// 服务监听地址（显示用），例如 127.0.0.1:3066
    pub addr: String,
    /// 日志目录
    pub log_dir: String,
    /// 悬停提示
    pub tip: String,
}

/// 启动托盘图标（后台线程 + 消息循环）。
pub fn spawn(opts: TrayOptions, stop: Arc<AtomicBool>) -> bool {
    #[cfg(windows)]
    {
        std::thread::Builder::new()
            .name("xhx2api-tray".into())
            .spawn(move || imp::run(opts, stop))
            .is_ok()
    }
    #[cfg(not(windows))]
    {
        let _ = (opts, stop);
        false
    }
}

/// 弹出致命错误提示框（Windows）；其它平台忽略。
pub fn show_error(msg: &str) {
    #[cfg(windows)]
    imp::show_error(msg);
    #[cfg(not(windows))]
    {
        let _ = msg;
    }
}

/// 用系统默认浏览器打开地址（托盘点击、启动时自动打开都用它）。
pub fn open_url(url: &str) {
    #[cfg(windows)]
    imp::open_url(url);
    #[cfg(not(windows))]
    {
        let _ = url;
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::logx;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::OnceLock;
    use windows_sys::core::GUID;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GetCursorPos, GetMessageW, HICON, HMENU, IDC_ARROW, IDI_APPLICATION,
        IMAGE_ICON, LoadCursorW, LoadIconW, LoadImageW, LR_DEFAULTSIZE, LR_LOADFROMFILE,
        HWND_MESSAGE, MB_ICONERROR, MB_OK, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
        MessageBoxW, PostQuitMessage,
        RegisterClassExW, RegisterWindowMessageW, SetForegroundWindow, TranslateMessage, CS_HREDRAW,
        SW_SHOWNORMAL, TPM_RIGHTBUTTON, WNDCLASSEXW, WM_APP, WM_COMMAND, WM_DESTROY, WM_LBUTTONUP,
        WM_RBUTTONUP, WS_EX_TOOLWINDOW,
    };

    /// 内嵌的托盘图标文件（32x32 32bpp ICO）。
    const ICON_FILE: &[u8] = include_bytes!("../assets/tray.ico");

    /// 托盘回调消息。
    const WM_TRAY: u32 = WM_APP + 1;
    /// 部分环境用 WM_CONTEXTMENU 代替 WM_RBUTTONUP，一并处理。
    const WM_CONTEXTMENU: u32 = 0x0071;

    const ID_OPEN_PANEL: usize = 1001;
    const ID_SHOW_ADDR: usize = 1002;
    const ID_OPEN_LOGS: usize = 1003;
    const ID_EXIT: usize = 1004;

    const NIM_ADD: u32 = 0;
    const NIM_MODIFY: u32 = 1;
    const NIM_SETVERSION: u32 = 3;
    const NIF_MESSAGE: u32 = 0x0000_0001;
    const NIF_ICON: u32 = 0x0000_0002;
    const NIF_TIP: u32 = 0x0000_0004;
    const NIF_INFO: u32 = 0x0000_0010;
    const NIIF_INFO: u32 = 0x0000_0001;
    /// NOTIFYICON_VERSION_4：回调消息里事件码放在 lParam 的低 16 位。
    const NOTIFYICON_VERSION_4: u32 = 4;

    /// Win32 的 NOTIFYICONDATAW（按真实布局自行声明，字段顺序/尺寸与 SDK 一致）。
    #[repr(C)]
    struct NotifyIconDataW {
        cb_size: u32,
        h_wnd: HWND,
        u_id: u32,
        u_flags: u32,
        u_callback_message: u32,
        h_icon: HICON,
        sz_tip: [u16; 128],
        dw_state: u32,
        dw_state_mask: u32,
        sz_info: [u16; 256],
        /// 与 uTimeout 共用union：NIM_SETVERSION 时是版本号，NIM_MODIFY 弹气泡时是超时毫秒。
        u_version_or_timeout: u32,
        sz_info_title: [u16; 64],
        dw_info_flags: u32,
        guid_item: GUID,
        h_balloon_icon: HICON,
    }

    impl NotifyIconDataW {
        fn new(hwnd: HWND, icon: HICON) -> Self {
            Self {
                cb_size: std::mem::size_of::<NotifyIconDataW>() as u32,
                h_wnd: hwnd,
                u_id: 1,
                u_flags: 0,
                u_callback_message: WM_TRAY,
                h_icon: icon,
                sz_tip: [0; 128],
                dw_state: 0,
                dw_state_mask: 0,
                sz_info: [0; 256],
                u_version_or_timeout: 0,
                sz_info_title: [0; 64],
                dw_info_flags: 0,
                guid_item: GUID {
                    data1: 0,
                    data2: 0,
                    data3: 0,
                    data4: [0; 8],
                },
                h_balloon_icon: std::ptr::null_mut(),
            }
        }
    }

    // 自行声明这两个 Win32 入口：windows-sys 的 TrackPopupMenu 少了参数且把
    // 返回值写成了 BOOL（真实返回值是菜单项 id），NOTIFYICONDATAW 的布局也不一致。
    #[link(name = "shell32")]
    extern "system" {
        #[link_name = "Shell_NotifyIconW"]
        fn shell_notify_icon_w(msg: u32, data: *const NotifyIconDataW) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        #[link_name = "TrackPopupMenu"]
        fn track_popup_menu(
            hmenu: HMENU,
            uflags: u32,
            x: i32,
            y: i32,
            nreserved: i32,
            hwnd: HWND,
            prc_rect: *const RECT,
            dw_tp_params: usize,
        ) -> u32;
    }

    struct State {
        panel_url: String,
        log_dir: String,
        addr: String,
        tip: String,
        stop: Arc<AtomicBool>,
    }

    static STATE: OnceLock<State> = OnceLock::new();
    /// 小图标句柄（HICON 是裸指针，用 usize 存才能放进静态变量）。
    static ICON: AtomicUsize = AtomicUsize::new(0);
    /// Explorer 重启后会广播 TaskbarCreated，需要重新登记图标。
    static TASKBAR_CREATED: AtomicUsize = AtomicUsize::new(0);
    /// 上一次左键点击时间（毫秒），用来避开双击时重复开页面。
    static LAST_CLICK: AtomicU64 = AtomicU64::new(0);
    /// 菜单里是否已经选过项（用来区分「选中某项」和「直接取消菜单」）。
    static MENU_SELECTED: AtomicBool = AtomicBool::new(false);

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 把字符串写进定长 UTF-16 缓冲。
    fn fill(buf: &mut [u16], s: &str) {
        for (i, ch) in s.encode_utf16().enumerate() {
            if i >= buf.len() - 1 {
                break;
            }
            buf[i] = ch;
        }
    }

    /// 加载图标：先把内嵌 .ico 落成临时文件，再让 Windows 自己解析。
    fn load_icons() -> (HICON, HICON) {
        unsafe {
            let fallback = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
            let path = std::env::temp_dir().join("xhx2api_tray.ico");
            if let Err(e) = std::fs::write(&path, ICON_FILE) {
                logx::warn(&format!("[tray] 写出图标临时文件失败：{}", e));
                return (fallback, fallback);
            }
            let p = wide(&path.to_string_lossy());
            let big = LoadImageW(
                std::ptr::null_mut(),
                p.as_ptr(),
                IMAGE_ICON,
                0,
                0,
                LR_LOADFROMFILE | LR_DEFAULTSIZE,
            );
            let small = LoadImageW(std::ptr::null_mut(), p.as_ptr(), IMAGE_ICON, 16, 16, LR_LOADFROMFILE);
            let _ = std::fs::remove_file(&path);
            if big.is_null() || small.is_null() {
                logx::warn("[tray] 图标文件解析失败，改用系统默认图标");
                return (fallback, fallback);
            }
            (small, big)
        }
    }

    /// 弹出错误提示框。
    pub fn show_error(msg: &str) {
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                wide(msg).as_ptr(),
                wide("商汤小浣熊反代").as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }

    /// 打开 URL / 目录。
    pub fn open_url(url: &str) {
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                wide("open").as_ptr(),
                wide(url).as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
        }
    }

    /// 组装一份图标数据（tooltip 带服务地址）。
    fn build_data(hwnd: HWND, icon: HICON) -> NotifyIconDataW {
        let mut data = NotifyIconDataW::new(hwnd, icon);
        data.u_flags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        if let Some(st) = STATE.get() {
            fill(&mut data.sz_tip, &st.tip);
        }
        data
    }

    /// 托盘线程主体：建隐藏窗口 → 注册图标 → 消息循环。
    pub fn run(opts: TrayOptions, stop: Arc<AtomicBool>) {
        let tip = if opts.tip.trim().is_empty() {
            format!("商汤小浣熊反代 · {}", opts.addr)
        } else {
            format!("{} · {}", opts.tip.trim(), opts.addr)
        };
        let _ = STATE.set(State {
            panel_url: opts.panel_url.clone(),
            log_dir: opts.log_dir.clone(),
            addr: opts.addr.clone(),
            tip: tip.clone(),
            stop: stop.clone(),
        });
        unsafe {
            let hinst = GetModuleHandleW(std::ptr::null());
            let (icon_small, icon_big) = load_icons();
            ICON.store(icon_small as usize, Ordering::SeqCst);

            let class = wide("XHX2ApiTrayWnd");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: icon_big,
                hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class.as_ptr(),
                hIconSm: icon_small,
            };
            if RegisterClassExW(&wc) == 0 {
                logx::warn("[tray] 注册窗口类失败，托盘图标不可用");
                return;
            }
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class.as_ptr(),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                hinst,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                logx::warn("[tray] 创建托盘窗口失败，托盘图标不可用");
                return;
            }
            let taskbar_created = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
            TASKBAR_CREATED.store(taskbar_created as usize, Ordering::SeqCst);

            if add_icon(hwnd, icon_small) {
                logx::info(&format!(
                    "[tray] 托盘图标已就绪（图标句柄 0x{:x}，服务 {}，面板 {}）",
                    icon_small as usize,
                    opts.addr,
                    opts.panel_url
                ));
                show_balloon(hwnd, icon_small);
            }

            let mut msg: MSG = std::mem::zeroed();
            loop {
                let r = GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0);
                if r <= 0 {
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = DestroyWindow(hwnd);
        }
    }

    /// 登记托盘图标，返回是否成功。
    unsafe fn add_icon(hwnd: HWND, icon: HICON) -> bool {
        let mut data = build_data(hwnd, icon);
        if shell_notify_icon_w(NIM_ADD, &data) == 0 {
            logx::warn("[tray] 添加托盘图标失败（Shell_NotifyIconW 返回 0）");
            return false;
        }
        // 切到 NOTIFYICON_VERSION_4，回调消息里事件码在 lParam 低 16 位。
        data.u_flags = 0;
        data.u_version_or_timeout = NOTIFYICON_VERSION_4;
        shell_notify_icon_w(NIM_SETVERSION, &data);
        true
    }

    /// 启动气泡通知：即便图标被折叠到「^」里，也能第一时间看到服务地址。
    unsafe fn show_balloon(hwnd: HWND, icon: HICON) {
        let mut data = build_data(hwnd, icon);
        data.u_flags = NIF_INFO;
        data.dw_info_flags = NIIF_INFO;
        data.u_version_or_timeout = 10_000;
        fill(&mut data.sz_info_title, "商汤小浣熊反代已启动");
        let text = match STATE.get() {
            Some(st) => format!("服务地址：{}　管理面板：{}", st.addr, st.panel_url),
            None => return,
        };
        fill(&mut data.sz_info, &text);
        shell_notify_icon_w(NIM_MODIFY, &data);
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAY => {
                // 托盘回调：事件码在 lParam 低 16 位（NOTIFYICON_VERSION_4）。
                let event = (lparam & 0xFFFF) as u32;
                match event {
                    WM_LBUTTONUP => {
                        // 左键：直接打开管理面板（双击只开一次）。
                        open_panel_once();
                    }
                    WM_RBUTTONUP | WM_CONTEXTMENU => {
                        // 右键：弹菜单。菜单里的选择通过 WM_COMMAND 回调处理；
                        // 直接取消菜单时按需求快捷打开管理面板。
                        show_menu(hwnd);
                    }
                    _ => {}
                }
                0
            }
            WM_COMMAND => {
                on_command((wparam & 0xFFFF) as usize);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => {
                let tb = TASKBAR_CREATED.load(Ordering::SeqCst) as u32;
                if tb != 0 && msg == tb {
                    // Explorer 重启后重新登记图标。
                    let icon = ICON.load(Ordering::SeqCst) as HICON;
                    add_icon(hwnd, icon);
                    0
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
        }
    }

    fn open_panel() {
        if let Some(st) = STATE.get() {
            open_url(&st.panel_url);
        }
    }

    /// 左键打开面板；500 毫秒内的第二次点击（双击）忽略，避免开两个页面。
    fn open_panel_once() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let last = LAST_CLICK.swap(now, Ordering::SeqCst);
        if now.saturating_sub(last) < 500 {
            return;
        }
        open_panel();
    }

    fn on_command(id: usize) {
        let st = match STATE.get() {
            Some(s) => s,
            None => return,
        };
        MENU_SELECTED.store(true, Ordering::SeqCst);
        logx::info(&format!("[tray] 菜单选择：{}", id));
        match id {
            ID_OPEN_PANEL => open_url(&st.panel_url),
            ID_SHOW_ADDR => {
                // 灰显项，仅用于展示服务地址；点它也直接打开面板。
                open_url(&st.panel_url);
            }
            ID_OPEN_LOGS => {
                if !st.log_dir.is_empty() {
                    open_url(&st.log_dir);
                }
            }
            ID_EXIT => {
                logx::info("[tray] 收到退出指令，正在停止服务…");
                st.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            _ => {}
        }
    }

    /// 弹出右键菜单；菜单项选择通过 WM_COMMAND 回调通知。
    fn show_menu(hwnd: HWND) {
        unsafe {
            let st = match STATE.get() {
                Some(s) => s,
                None => return,
            };
            logx::info(&format!("[tray] 右键菜单已弹出（服务地址：{}）", st.addr));
            let menu = CreatePopupMenu();
            AppendMenuW(menu, MF_STRING, ID_OPEN_PANEL, wide("打开管理面板").as_ptr());
            AppendMenuW(
                menu,
                MF_GRAYED,
                ID_SHOW_ADDR,
                wide(&format!("服务地址：{}", st.addr)).as_ptr(),
            );
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            AppendMenuW(menu, MF_STRING, ID_OPEN_LOGS, wide("打开日志目录").as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            AppendMenuW(menu, MF_STRING, ID_EXIT, wide("退出服务").as_ptr());
            let mut pt: POINT = std::mem::zeroed();
            GetCursorPos(&mut pt);
            // 前台化后再弹菜单，否则点击别处菜单不会消失。
            SetForegroundWindow(hwnd);
            track_popup_menu(
                menu,
                TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                0,
                hwnd,
                std::ptr::null(),
                0,
            );
            DestroyMenu(menu);
            // TrackPopupMenu 的返回值在不同系统上并不可靠（取消时也可能返回非 0），
            // 因此以「有没有收到 WM_COMMAND」为准。
            if !MENU_SELECTED.swap(false, Ordering::SeqCst) {
                logx::info("[tray] 菜单已取消，按需快捷打开管理面板");
                open_panel();
            }
        }
    }
}
