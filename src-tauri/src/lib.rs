mod engine;

use serde_json::Value;
use tauri::Manager;

use engine::image::validate_path;

/* ===== 窗口底色（Windows）=====
 * 窗口变高时，新露出的客户区需要被重绘才不是黑的。但 tao 的 WM_PAINT 分支不调用
 * BeginPaint（也就不会触发 WM_ERASEBKGND），这块区域实际无人绘制 → DWM 合成时呈黑色，
 * 即切换「默认 / 自定义 / 指定大小」页签时底部「闪一下黑」。
 * 修法很简单：把窗口底色设为页面同色，并在窗口尺寸变化后主动把新露出的那一条填成底色。
 * 只用到几个 Win32 函数，手写 FFI，不引入额外依赖。
 */
#[cfg(windows)]
mod winbg {
    use std::sync::atomic::{AtomicI32, Ordering};

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    const GCLP_HBRBACKGROUND: i32 = -10;

    #[link(name = "user32")]
    extern "system" {
        fn GetClientRect(hwnd: isize, rect: *mut Rect) -> i32;
        fn GetDC(hwnd: isize) -> isize;
        fn ReleaseDC(hwnd: isize, hdc: isize) -> i32;
        fn FillRect(hdc: isize, rect: *const Rect, brush: isize) -> i32;
        fn SetClassLongPtrW(hwnd: isize, index: i32, new_long: isize) -> isize;
    }

    #[link(name = "gdi32")]
    extern "system" {
        /// CreateSolidBrush 参数为 COLORREF：0x00BBGGRR
        fn CreateSolidBrush(color: u32) -> isize;
        fn DeleteObject(obj: isize) -> i32;
    }

    /// 当前窗口底色（COLORREF），默认 #F7F8FA（浅色主题页面底色）
    static BG: AtomicI32 = AtomicI32::new(0x00FAF8F7);
    /// 上一次的客户区高度，用于只填新增的那一条区域（避免整屏重绘导致闪烁）
    static LAST_H: AtomicI32 = AtomicI32::new(0);

    /// 把 "#RRGGBB" 解析为 COLORREF（0x00BBGGRR）
    pub fn parse_color(hex: &str) -> Option<u32> {
        let s = hex.trim().trim_start_matches('#');
        if s.len() != 6 {
            return None;
        }
        let v = u32::from_str_radix(s, 16).ok()?;
        let r = (v >> 16) & 0xFF;
        let g = (v >> 8) & 0xFF;
        let b = v & 0xFF;
        Some((b << 16) | (g << 8) | r)
    }

    /// 更新底色（前端切换主题时调用）
    pub fn set_bg(hex: &str) {
        if let Some(c) = parse_color(hex) {
            BG.store(c as i32, Ordering::SeqCst);
        }
    }

    /// 同步窗口类背景刷（少数由系统擦除的路径会用到它）
    pub fn set_brush(hwnd: isize) {
        unsafe {
            let brush = CreateSolidBrush(BG.load(Ordering::SeqCst) as u32);
            if brush != 0 {
                SetClassLongPtrW(hwnd, GCLP_HBRBACKGROUND, brush);
            }
        }
    }

    /// 窗口尺寸变化后立即把新露出的客户区填成底色（消除 DWM 合成出的黑条）
    pub fn paint_grown_area(hwnd: isize) {
        unsafe {
            let mut rc = Rect::default();
            if GetClientRect(hwnd, &mut rc) == 0 {
                return;
            }
            let prev = LAST_H.swap(rc.bottom, Ordering::SeqCst);
            // 只在变高时补画下方新增条带；变矮或首次（prev=0）无需处理
            if prev <= 0 || rc.bottom <= prev {
                return;
            }
            let hdc = GetDC(hwnd);
            if hdc == 0 {
                return;
            }
            let brush = CreateSolidBrush(BG.load(Ordering::SeqCst) as u32);
            if brush != 0 {
                let band = Rect {
                    left: 0,
                    top: prev,
                    right: rc.right,
                    bottom: rc.bottom,
                };
                FillRect(hdc, &band, brush);
                DeleteObject(brush);
            }
            ReleaseDC(hwnd, hdc);
        }
    }
}

/// 页面底色（浅色主题），与 styles.css 的 --bg-2 一致
#[cfg_attr(not(windows), allow(dead_code))]
const BG_LIGHT: &str = "#F7F8FA";

/// 切换窗口底色（前端切换主题时调用，保证窗口 resize 露出的区域与页面同色）
#[tauri::command]
fn set_window_bg(color: String) {
    #[cfg(windows)]
    {
        winbg::set_bg(&color);
    }
    #[cfg(not(windows))]
    {
        let _ = &color;
    }
}

/// 应用信息（供「版权信息」弹窗显示）—— 版本/作者/版权与 tauri.conf.json 单一数据源，升级只改一处
#[tauri::command]
fn get_app_info(app: tauri::AppHandle) -> Value {
    let cfg = app.config();
    let version = app.package_info().version.to_string();
    serde_json::json!({
        "名称": cfg.product_name.clone().unwrap_or_else(|| "轻图 LitePic".into()),
        "版本": version,
        "作者": cfg.bundle.publisher.clone().unwrap_or_else(|| "群像设计工作室".into()),
        "版权": cfg.bundle.copyright.clone().unwrap_or_else(|| "© 群像设计工作室".into()),
        "语言": "简体中文（中国大陆）"
    })
}

/// 开源项目清单条目（与关于弹窗「开源项目致谢」一致）
#[derive(serde::Serialize)]
struct LicenseItem {
    n: String,
    a: String,
    l: String,
    u: String,
}

/// 开源项目清单（实际打包并在运行时使用的直接依赖），供关于弹窗展示
#[tauri::command]
fn get_licenses() -> Vec<LicenseItem> {
    licenses()
}

/// 开源项目清单（与官网 / 关于弹窗一致）
fn licenses() -> Vec<LicenseItem> {
    vec![
        LicenseItem { n: "Tauri".into(), a: "Tauri Contributors".into(), l: "Apache-2.0 OR MIT".into(), u: "https://github.com/tauri-apps/tauri".into() },
        LicenseItem { n: "tauri-plugin-dialog".into(), a: "Tauri Contributors".into(), l: "Apache-2.0 OR MIT".into(), u: "https://github.com/tauri-apps/plugins-workspace".into() },
        LicenseItem { n: "tauri-plugin-opener".into(), a: "Tauri Contributors".into(), l: "Apache-2.0 OR MIT".into(), u: "https://github.com/tauri-apps/plugins-workspace".into() },
        LicenseItem { n: "serde".into(), a: "David Tolnay".into(), l: "MIT OR Apache-2.0".into(), u: "https://github.com/serde-rs/serde".into() },
        LicenseItem { n: "serde_json".into(), a: "David Tolnay".into(), l: "MIT OR Apache-2.0".into(), u: "https://github.com/serde-rs/json".into() },
        LicenseItem { n: "indexmap".into(), a: "indexmap contributors".into(), l: "Apache-2.0 OR MIT".into(), u: "https://github.com/indexmap-rs/indexmap".into() },
        LicenseItem { n: "image".into(), a: "The image-rs Developers".into(), l: "MIT OR Apache-2.0".into(), u: "https://github.com/image-rs/image".into() },
        LicenseItem { n: "oxipng".into(), a: "Joshua Holmer".into(), l: "MIT".into(), u: "https://github.com/shssoichiro/oxipng".into() },
        LicenseItem { n: "mozjpeg".into(), a: "Kornel".into(), l: "IJG".into(), u: "https://github.com/ImageOptim/mozjpeg-rust".into() },
        LicenseItem { n: "mozjpeg-sys".into(), a: "Kornel".into(), l: "IJG AND Zlib AND BSD-3-Clause".into(), u: "https://github.com/kornelski/mozjpeg-sys".into() },
        LicenseItem { n: "webp".into(), a: "Jared Forth".into(), l: "MIT OR Apache-2.0".into(), u: "https://github.com/jaredforth/webp".into() },
        LicenseItem { n: "libwebp-sys".into(), a: "XianYou, Kornel Lesiński".into(), l: "MIT AND BSD-3-Clause".into(), u: "https://github.com/NoXF/libwebp-sys".into() },
        LicenseItem { n: "gif".into(), a: "The image-rs Developers".into(), l: "MIT OR Apache-2.0".into(), u: "https://github.com/image-rs/image-gif".into() },
        LicenseItem { n: "color_quant".into(), a: "nwin".into(), l: "MIT".into(), u: "https://github.com/image-rs/color_quant".into() },
        LicenseItem { n: "@tauri-apps/api".into(), a: "Tauri Contributors".into(), l: "Apache-2.0 OR MIT".into(), u: "https://github.com/tauri-apps/tauri".into() },
        LicenseItem { n: "@tauri-apps/plugin-dialog".into(), a: "Tauri Contributors".into(), l: "Apache-2.0 OR MIT".into(), u: "https://github.com/tauri-apps/plugins-workspace".into() },
        LicenseItem { n: "@tauri-apps/plugin-opener".into(), a: "Tauri Contributors".into(), l: "Apache-2.0 OR MIT".into(), u: "https://github.com/tauri-apps/plugins-workspace".into() },
        LicenseItem { n: "Inter".into(), a: "The Inter Project Authors".into(), l: "OFL-1.1".into(), u: "https://github.com/rsms/inter".into() },
        LicenseItem { n: "Source Han Sans".into(), a: "Adobe".into(), l: "OFL-1.1".into(), u: "https://github.com/adobe-fonts/source-han-sans".into() },
    ]
}

/// 许可证全文条目（编译期嵌入，供关于弹窗离线查看）
#[derive(serde::Serialize)]
struct LicenseText {
    id: String,
    title: String,
    text: String,
}

/// 许可证全文（含各组件版权声明与许可条款）
#[tauri::command]
fn get_license_texts() -> Vec<LicenseText> {
    vec![
        LicenseText { id: "MIT".into(), title: "MIT License".into(), text: include_str!("../../licenses/MIT.txt").into() },
        LicenseText { id: "Apache-2.0".into(), title: "Apache License, Version 2.0".into(), text: include_str!("../../licenses/Apache-2.0.txt").into() },
        LicenseText { id: "BSD-3-Clause".into(), title: "BSD 3-Clause License".into(), text: include_str!("../../licenses/BSD-3-Clause.txt").into() },
        LicenseText { id: "Zlib".into(), title: "zlib License".into(), text: include_str!("../../licenses/Zlib.txt").into() },
        LicenseText { id: "MPL-2.0".into(), title: "Mozilla Public License Version 2.0".into(), text: include_str!("../../licenses/MPL-2.0.txt").into() },
        LicenseText { id: "Unicode-3.0".into(), title: "Unicode License v3".into(), text: include_str!("../../licenses/Unicode-3.0.txt").into() },
        LicenseText { id: "Unlicense".into(), title: "The Unlicense".into(), text: include_str!("../../licenses/Unlicense.txt").into() },
        LicenseText { id: "0BSD".into(), title: "BSD Zero Clause License".into(), text: include_str!("../../licenses/0BSD.txt").into() },
        LicenseText { id: "CC0-1.0".into(), title: "Creative Commons CC0 1.0 Universal".into(), text: include_str!("../../licenses/CC0-1.0.txt").into() },
        LicenseText { id: "MIT-0".into(), title: "MIT No Attribution".into(), text: include_str!("../../licenses/MIT-0.txt").into() },
        LicenseText { id: "IJG".into(), title: "Independent JPEG Group License".into(), text: include_str!("../../licenses/IJG.txt").into() },
        LicenseText { id: "OFL-1.1".into(), title: "SIL Open Font License 1.1".into(), text: include_str!("../../licenses/OFL-1.1.txt").into() },
    ]
}

/// 压缩命令：前端传入文件路径数组 + 选项，后台线程执行并推送进度。
/// 路径校验已下沉到单文件（engine::compress_one）：任一路径失效只让该条
/// 标红，不再整批 Err —— 此前一个失效路径会把整批文件全部标为失败。
#[tauri::command]
async fn compress_files(
    app: tauri::AppHandle,
    paths: Vec<String>,
    options: engine::CompressOptions,
) -> Result<Vec<engine::CompressResult>, String> {
    // output_dir 同样要校验：它会被 create_dir_all 直接用于建目录并写入，
    // 不校验等于允许相对路径/任意路径注入
    if let Some(dir) = options.output_dir.as_deref() {
        validate_path(dir)?;
    }
    tauri::async_runtime::spawn_blocking(move || engine::compress(&app, paths, options))
        .await
        .map_err(|e| e.to_string())?
}

/// 还原命令：把备份文件覆盖回原文件。
/// 逐项独立执行（校验+还原都在 engine::restore_one 内）：单项失败只影响
/// 该项（结果里带 error），其余文件照常还原；整体用 spawn_blocking 避免大备份
/// 还原的同步 IO 阻塞异步运行时（其他命令均为同款处理）。
#[tauri::command]
async fn restore_files(items: Vec<engine::RestoreItem>) -> Result<Vec<engine::RestoreResult>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        Ok(items.into_iter().map(engine::restore_one).collect::<Vec<_>>())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 展开命令：把文件/目录路径展开为图片文件列表（目录支持递归），后台线程执行避免阻塞
#[tauri::command]
async fn expand_paths(paths: Vec<String>, recursive: bool) -> Result<Vec<String>, String> {
    for p in &paths {
        validate_path(p)?;
    }
    tauri::async_runtime::spawn_blocking(move || engine::expand_paths(paths, recursive))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            // 高 DPI（如系统 200% 缩放）下，任务栏/开始菜单需要足够大的窗口图标位图，
            // 否则系统会把小图标放大导致模糊。显式设置 256px 高清图标（任何 DPI 下都是缩小显示）。
            if let Some(win) = app.get_webview_window("main") {
                win.set_icon(tauri::include_image!("./icons/128x128@2x.png"))?;
                #[cfg(windows)]
                {
                    winbg::set_bg(BG_LIGHT);
                    if let Ok(hwnd) = win.hwnd() {
                        winbg::set_brush(hwnd.0 as isize);
                    }
                    // 窗口变高后，新露出的客户区无人绘制会被 DWM 合成成黑色（切 tab 闪黑），
                    // 在 Resized 事件里立刻把它刷成页面底色
                    let w = win.clone();
                    win.on_window_event(move |ev| {
                        if let tauri::WindowEvent::Resized(_) = ev {
                            if let Ok(hwnd) = w.hwnd() {
                                winbg::paint_grown_area(hwnd.0 as isize);
                            }
                        }
                    });
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_app_info,
            compress_files,
            restore_files,
            expand_paths,
            set_window_bg,
            get_licenses,
            get_license_texts
        ])
        .run(tauri::generate_context!())
        .expect("error while running LitePic");
}
