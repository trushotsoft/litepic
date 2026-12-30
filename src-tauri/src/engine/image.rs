// 图片压缩引擎 —— LitePic 核心
// 编码器可插拔：换 / 新增压缩库只需改 encode 相关函数，上层逻辑零改动。
//
// 已接入（闭源安全，全宽松协议）：
//   - PNG  无损优化：oxipng  (MIT)
//   - JPEG 有损编码：mozjpeg (BSD-3-Clause)
//   - WebP 编解码  ：image crate 内置 libwebp (BSD-3-Clause)
//   - GIF  颜色量化：gif (MIT/Apache-2.0) + color_quant (MIT) —— 减少调色板色数来压缩
//   - 解码 / 缩放  ：image crate (MIT/Apache-2.0)

use std::io::Cursor;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tauri::Emitter;

use image::{GenericImageView, ImageDecoder, ImageEncoder};

// ---------- Windows 长路径（>260）支持 ----------
// 默认 std::fs 受 MAX_PATH(260) 限制；对绝对路径加 `\\?\` 前缀即可解除该限制。
// 相对路径保持原样（前缀仅对绝对路径有效）。
#[cfg(windows)]
pub fn long_path(path: &Path) -> PathBuf {
    if !path.is_absolute() {
        return path.to_path_buf();
    }
    let s = path.to_string_lossy().replace('/', "\\");
    if s.starts_with("\\\\?\\") {
        PathBuf::from(s)
    } else if s.starts_with("\\\\") {
        // UNC 路径：\\server\share → \\?\UNC\server\share
        PathBuf::from(format!("\\\\?\\UNC{}", &s[1..]))
    } else {
        PathBuf::from(format!("\\\\?\\{}", s))
    }
}
#[cfg(not(windows))]
pub fn long_path(path: &Path) -> PathBuf {
    path.to_path_buf()
}

// ---------- 数据结构 ----------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CompressOptions {
    pub mode: String,            // "default" | "custom" | "target"
    pub format: String,          // "keep" | "jpeg" | "png" | "webp"
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub quality: String,         // "lossless" | "high" | "balanced" | "compressed"
    pub backup: bool,
    pub recursive: bool,
    pub output_dir: Option<String>,
    pub target_bytes: Option<u64>,
    pub strategy: String,        // "size_first" | "quality_first"
}

impl Default for CompressOptions {
    fn default() -> Self {
        Self {
            mode: "default".into(),
            format: "keep".into(),
            max_width: None,
            max_height: None,
            quality: "balanced".into(),
            backup: false,
            recursive: false,
            output_dir: None,
            target_bytes: None,
            strategy: "size_first".into(),
        }
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CompressResult {
    pub name: String,
    pub path: String,
    pub original_size: u64,
    pub new_size: Option<u64>,
    pub saved_percent: Option<f64>,
    pub status: String,          // "done" | "failed"
    pub error: Option<String>,
    pub backup_path: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreItem {
    pub path: String,
    pub backup_path: String,
}

/// 还原结果：带回落盘后的真实大小，供前端刷新条目（否则界面仍显示压缩后的旧大小）。
/// error 非空表示该项还原失败（size 无意义）：单项失败不再让整批 Err，
/// 前端据此把失败项标红、其余条目照常刷新。
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RestoreResult {
    pub path: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

// ---------- 入口 ----------

/// 校验路径为绝对路径且存在（防御非法参数注入）。
/// 供命令层与单文件压缩共用：压缩时按「单文件失败」上报而不是整批否决。
pub fn validate_path(p: &str) -> Result<(), String> {
    let path = Path::new(p);
    if !path.is_absolute() {
        return Err(format!("路径必须是绝对路径: {p}"));
    }
    if !long_path(path).exists() {
        return Err(format!("路径不存在: {p}"));
    }
    Ok(())
}

/// 轻量信号量：std::sync::Semaphore 尚未进 Rust 稳定版（仅 nightly），用 Mutex+Condvar 自实现，
/// 用于限制同时压缩的文件数（CPU 密集任务避免几百线程同时跑）
struct Semaphore {
    count: std::sync::Mutex<usize>,
    cond: std::sync::Condvar,
}

impl Semaphore {
    fn new(n: usize) -> Self {
        Self { count: std::sync::Mutex::new(n), cond: std::sync::Condvar::new() }
    }

    /// 阻塞获取许可；返回 RAII guard，drop 时自动释放（压缩中 panic 也不会卡死其他线程）
    fn acquire(&self) -> SemaphorePermit<'_> {
        let mut c = self.count.lock().unwrap();
        while *c == 0 {
            c = self.cond.wait(c).unwrap();
        }
        *c -= 1;
        SemaphorePermit { sem: self }
    }
}

struct SemaphorePermit<'a> {
    sem: &'a Semaphore,
}

impl Drop for SemaphorePermit<'_> {
    fn drop(&mut self) {
        *self.sem.count.lock().unwrap() += 1;
        self.sem.cond.notify_one();
    }
}

/// 展开路径：把目录（可选递归）枚举为图片文件列表；文件则按扩展名过滤。
/// 回传给前端的路径统一去掉 `\\?\` 前缀（见 strip_long_prefix）：否则同一文件用「添加文件」
/// 和「添加文件夹」两种方式加入时路径不同，会被当成两条、重复压缩。
pub fn expand_paths(paths: Vec<String>, recursive: bool) -> Result<Vec<String>, String> {
    const EXTS: [&str; 7] = ["jpg", "jpeg", "png", "gif", "webp", "bmp", "ico"];
    let mut out: Vec<String> = Vec::new();
    for p in paths {
        let path = long_path(Path::new(&p));
        if path.is_dir() {
            collect_images(&path, recursive, &EXTS, &mut out, 0);
        } else if path.is_file() {
            if let Some(ext) = path.extension() {
                let e = ext.to_string_lossy().to_lowercase();
                if EXTS.contains(&e.as_str()) {
                    out.push(strip_long_prefix(p));
                }
            }
        }
    }
    Ok(out)
}

/// 递归深度上限：junction / 符号链接可构成环，不设上限会无限递归
const MAX_SCAN_DEPTH: usize = 32;
/// 扫描时跳过的目录名：本工具自己生成的备份目录。否则重复压缩会把上次备份当新图再压一遍，备份无限膨胀
const EXCLUDED_DIRS: [&str; 1] = ["backup"];

fn collect_images(dir: &Path, recursive: bool, exts: &[&str], out: &mut Vec<String>, depth: usize) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(long_path(dir)) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let excluded = p
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .map(|n| EXCLUDED_DIRS.contains(&n.as_str()))
                .unwrap_or(false);
            if recursive && !excluded {
                collect_images(&p, recursive, exts, out, depth + 1);
            }
        } else if let Some(ext) = p.extension() {
            let e = ext.to_string_lossy().to_lowercase();
            if exts.contains(&e.as_str()) {
                out.push(strip_long_prefix(p.to_string_lossy().to_string()));
            }
        }
    }
}

/// 去掉 `\\?\` / `\\?\UNC\` 长路径前缀。仅在把路径回传给前端时调用，
/// 内部所有读写仍走 long_path 重新加前缀，不影响 >260 长路径支持。
fn strip_long_prefix(s: String) -> String {
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s
    }
}

pub fn compress(
    app: &tauri::AppHandle,
    paths: Vec<String>,
    options: CompressOptions,
) -> Result<Vec<CompressResult>, String> {
    let total = paths.len();
    // 并行压缩：每个文件独立处理，结果按原顺序回填（进度事件带 index，前端按序更新）
    let results = std::sync::Mutex::new(vec![None; total]);
    let results_ref = &results;
    let options_ref = &options;
    // 并发限流：压缩是 CPU 密集任务，几百个文件各开一线程会徒增线程/内存开销，限制同时执行数
    let semaphore = std::sync::Arc::new(Semaphore::new(8));
    // 「指定目录」模式下本次批次已预约的输出路径（防同名文件互相覆盖）。
    // 必须是批次级而非 static：static 会跨批次残留，第二次压缩同一批文件时会把已有输出
    // 误判为「本批次已占用」，于是输出成 a_1.jpg、a_2.jpg…，目录里堆满重复副本。
    let reserved = std::sync::Mutex::new(Vec::<String>::new());
    let reserved_ref = &reserved;
    // 共享切片引用：worker 闭包 move 捕获的是这个引用（Copy），不会搬走 paths 本体
    let paths_ref: &[String] = &paths;

    std::thread::scope(|scope| {
        // 固定工作线程数（与并发上限一致）：此前每文件 spawn 一线程，
        // Semaphore 只限「同时执行数」不限「线程总量」，上万文件=上万线程，
        // 内存与调度开销失控。改为 workers 个线程从共享队列领任务。
        let workers = total.min(8).max(1);
        let next_index = std::sync::Arc::new(std::sync::Mutex::new(0usize));
        for _ in 0..workers {
            let next_index = std::sync::Arc::clone(&next_index);
            let semaphore = std::sync::Arc::clone(&semaphore);
            scope.spawn(move || loop {
                let i = {
                    let mut n = next_index.lock().unwrap();
                    if *n >= total {
                        return;
                    }
                    let i = *n;
                    *n += 1;
                    i
                };
                let p = &paths_ref[i];
                // 最多 8 个文件同时压缩（permit 在闭包结束时自动 release）
                let _permit = semaphore.acquire();

                let name = file_name(p);
                let _ = app.emit(
                    "compress-progress",
                    serde_json::json!({ "index": i, "total": total, "name": name, "status": "processing" }),
                );

                // 单个文件 panic（极端图片触发 mozjpeg 的 resume_unwind、webp crate
                // 内部的 unwrap 等）若放行，会让整个 thread::scope 一起 panic，
                // 下面 into_inner() 那行根本执行不到 —— 已成功的其余文件统计全部丢失，
                // 界面显示成「全部失败」。这里逐文件兜住，只把该条标记为失败。
                // compress_one 捕获了 &Mutex（非 UnwindSafe），故必须配 AssertUnwindSafe。
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    compress_one(p, options_ref, reserved_ref)
                }))
                .unwrap_or_else(|_| {
                    eprintln!("[litepic] 压缩线程异常退出，已跳过：{p}");
                    CompressResult {
                        name: file_name(p),
                        path: p.to_string(),
                        original_size: 0,
                        new_size: None,
                        saved_percent: None,
                        status: "failed".into(),
                        error: Some("解码/编码异常，已跳过该文件".into()),
                        backup_path: None,
                    }
                });

                // 每处理完一个文件，立即把完整结果（原大小/新大小/节省/状态）推给前端
                let _ = app.emit(
                    "compress-progress",
                    serde_json::json!({ "index": i, "total": total, "result": result.clone() }),
                );
                results_ref.lock().unwrap()[i] = Some(result);
            });
        }
    });

    // 单个文件线程若 panic（极端图片触发解码器 panic），原实现会让整批结果丢失、
    // 甚至 expect 直接把命令打挂；改为给该条目标记失败，其余结果照常返回。
    let slots = results.into_inner().unwrap_or_else(|e| e.into_inner());
    Ok(slots
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            r.unwrap_or_else(|| CompressResult {
                name: file_name(&paths[i]),
                path: paths[i].clone(),
                original_size: 0,
                new_size: None,
                saved_percent: None,
                status: "failed".into(),
                error: Some("压缩线程异常退出，已跳过该文件".into()),
                backup_path: None,
            })
        })
        .collect())
}

/// 还原：把备份覆盖回原文件（逐项独立，见 restore_one）。
/// 覆盖前先把当前文件另存一份：否则用户在压缩之后做的修改会被静默覆盖、无法找回。
/// 成功返回回落盘后的真实大小；失败返回带 error 的结果（不中断其余条目）。
pub fn restore_one(item: RestoreItem) -> RestoreResult {
    // 越权防护：备份必须位于原文件同级的 backup/ 目录，且文件名源自该文件
    // （命名形如 `<原始名>_<时间戳>.<ext>`），否则可被用来覆盖任意已存在文件。
    if let Err(e) = validate_backup_item(&item) {
        return RestoreResult { path: item.path, size: 0, error: Some(e) };
    }
    if let Err(e) = backup_current(&item.path) {
        return RestoreResult { path: item.path, size: 0, error: Some(e) };
    }
    let target = long_path(Path::new(&item.path));
    // 原子替换：先拷贝到同目录临时文件再 rename。直接 fs::copy 覆盖原文件时，
    // 并发读取（压缩/重试）或中途失败会留下撕裂的半截文件
    let tmp = target.with_file_name(format!(
        ".litepic-restore-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    ));
    if let Err(e) = std::fs::copy(long_path(Path::new(&item.backup_path)), &tmp) {
        return RestoreResult {
            path: item.path,
            size: 0,
            error: Some(format!("还原失败: {e}")),
        };
    }
    if let Err(e) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return RestoreResult {
            path: item.path,
            size: 0,
            error: Some(format!("还原失败: {e}")),
        };
    }
    let size = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
    RestoreResult { path: item.path, size, error: None }
}

/// 备份项合法性校验（原命令层逻辑下沉到引擎，供还原与测试共用）。
fn validate_backup_item(item: &RestoreItem) -> Result<(), String> {
    validate_path(&item.path)?;
    validate_path(&item.backup_path)?;
    let path = std::path::Path::new(&item.path);
    let backup = std::path::Path::new(&item.backup_path);
    let backup_dir = path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("backup");
    if backup.parent() != Some(backup_dir.as_path()) {
        return Err(format!("备份文件不在该文件同级 backup 目录: {}", item.backup_path));
    }
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let bname = backup.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    // 备份命名形如 `<原始名>_<时间戳>.<ext>`，要求文件名以原始 stem 开头且其后紧跟 `_`，
    // 避免不同文件（stem 互为前缀）的备份被误用覆盖
    let name_ok = !bname.is_empty()
        && bname.len() > stem.len()
        && bname.starts_with(&stem)
        && bname.as_bytes()[stem.len()] == b'_';
    if !name_ok || backup == path {
        return Err(format!("备份文件名与该文件不匹配: {}", item.backup_path));
    }
    Ok(())
}

/// 把「当前文件」另存到同级 backup/ 目录，命名 `<stem>_<ts>_before-restore.<ext>`。
/// 该文件位于 backup/ 内，扫描时会跳过，不会被当成新图片重复压缩。
fn backup_current(path: &str) -> Result<Option<String>, String> {
    let orig = Path::new(path);
    if !long_path(orig).is_file() {
        return Ok(None);
    }
    let stem = orig.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = orig.extension().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let backup_dir = orig.parent().unwrap_or_else(|| Path::new(".")).join("backup");
    std::fs::create_dir_all(long_path(&backup_dir)).map_err(|e| format!("创建备份目录失败: {e}"))?;
    let ts = backup_timestamp();
    let backup_name = if ext.is_empty() {
        format!("{stem}_{ts}_before-restore")
    } else {
        format!("{stem}_{ts}_before-restore.{ext}")
    };
    let backup_path = backup_dir.join(backup_name);
    std::fs::copy(long_path(orig), long_path(&backup_path)).map_err(|e| format!("备份当前文件失败: {e}"))?;
    Ok(Some(backup_path.to_string_lossy().to_string()))
}

// ---------- 单文件压缩 ----------

/// 单文件读入上限：压缩前需 std::fs::read 把整个文件读进内存，且 8 线程并发，
/// 超大文件会直接把内存打爆。超限直接返回明确错误，不再整文件读入。
const MAX_INPUT_BYTES: u64 = 200 * 1024 * 1024;
/// GIF 全帧驻留内存上限：每帧都是完整画布 RGBA 克隆，帧数本身没有上限，
/// 500 帧 1080p GIF ≈ 4GB，8 线程并发多张即可 OOM abort（catch_unwind 救不了 abort）
const MAX_GIF_FRAMES_BYTES: usize = 512 * 1024 * 1024;

fn compress_one(
    path: &str,
    opts: &CompressOptions,
    reserved: &std::sync::Mutex<Vec<String>>,
) -> CompressResult {
    let name = file_name(path);
    // 路径校验放在单文件内：任一路径失效只把该条标红，
    // 不再让整批 Err（前端曾把所有文件——含完全正常的——统一标失败）
    if let Err(e) = validate_path(path) {
        return CompressResult {
            name,
            path: path.to_string(),
            original_size: 0,
            new_size: None,
            saved_percent: None,
            status: "failed".into(),
            error: Some(e),
            backup_path: None,
        };
    }
    let original_size = std::fs::metadata(long_path(Path::new(path))).map(|m| m.len()).unwrap_or(0);

    if original_size > MAX_INPUT_BYTES {
        return CompressResult {
            name,
            path: path.to_string(),
            original_size,
            new_size: None,
            saved_percent: None,
            status: "failed".into(),
            error: Some(format!(
                "文件过大（{}）已跳过：单文件上限 {}",
                format_mb(original_size),
                format_mb(MAX_INPUT_BYTES)
            )),
            backup_path: None,
        };
    }

    let outcome: Result<(u64, Option<String>), String> = if opts.mode == "default" {
        compress_lossless(path, opts, reserved)
    } else {
        compress_with_reencode(path, opts, reserved)
    };

    match outcome {
        Ok((new_size, backup_path)) => {
            // 兜底已保证同格式重编码不会变大；负数仅出现在格式转换（用户主动换格式），如实上报
            let saved = if original_size > 0 {
                (original_size as f64 - new_size as f64) / original_size as f64 * 100.0
            } else {
                0.0
            };
            CompressResult {
                name,
                path: path.to_string(),
                original_size,
                new_size: Some(new_size),
                saved_percent: Some(saved),
                status: "done".into(),
                error: None,
                backup_path,
            }
        }
        Err(e) => CompressResult {
            name,
            path: path.to_string(),
            original_size,
            new_size: None,
            saved_percent: None,
            status: "failed".into(),
            error: Some(e),
            backup_path: None,
        },
    }
}

// ---------- 解码（应用 EXIF 方向） ----------

/// 解码单张图片并把像素按 EXIF Orientation 转正。
/// image ≥0.25.6 提供 ImageDecoder::orientation() 与 DynamicImage::apply_orientation()，
/// 零新增依赖。带旋转标记的 JPEG 若不转正，重编码后方向会错误；
/// 输出像素已转正，原 orientation 标记自然丢弃，是预期行为。
/// 注意：动图（GIF 帧解码）走 compress_gif，不经此函数。
/// 返回：像素（已按 EXIF 转正）+ 内嵌 ICC 色彩描述（若有）。
/// ICC 必须一路透传到编码端：AdobeRGB / Display P3 / ProPhoto 的图片内嵌 ICC 描述其
/// 真实色域，而 to_rgb8() / to_rgba8() 不做任何色彩管理变换、只把通道值原样取出；
/// 编码时若不把 ICC 写回，这些数值会被当作 sRGB 解释 → 颜色整体偏移。
/// 这正是宽色域照片「压缩之后颜色变了」的真实原因。
fn decode_image_upright(data: &[u8]) -> Result<(image::DynamicImage, Option<Vec<u8>>), String> {
    let reader = image::ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .map_err(|e| format!("解码失败: {e}"))?;
    let mut decoder = reader.into_decoder().map_err(|e| format!("解码失败: {e}"))?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    // icc_profile 必须在 from_decoder 消费掉 decoder 之前取
    let icc = decoder.icc_profile().ok().flatten();
    let mut img = image::DynamicImage::from_decoder(decoder).map_err(|e| format!("解码失败: {e}"))?;
    img.apply_orientation(orientation);
    Ok((img, icc))
}

/// 多帧容器检测：动图 WebP（VP8X animation 位 / ANIM chunk）与 APNG（acTL chunk）。
/// 重编码管线只解码第一帧，动图会被静默变成静态图——且结果几乎必然更小，
/// 「没更小就保留原文件」的兜底不会触发，原动图会被静态图覆盖（数据丢失）。
/// GIF 不在此列：compress_gif 逐帧处理，动画语义保留。
fn is_multiframe_container(ext: &str, data: &[u8]) -> bool {
    match ext {
        "webp" => {
            if data.len() > 20 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
                let mut off = 12usize;
                while off + 8 <= data.len() {
                    let fourcc = &data[off..off + 4];
                    let size =
                        u32::from_le_bytes([data[off + 4], data[off + 5], data[off + 6], data[off + 7]]) as usize;
                    if fourcc == b"VP8X" && off + 18 <= data.len() && data[off + 8] & 0x02 != 0 {
                        return true; // VP8X flags bit1 = animation
                    }
                    if fourcc == b"ANIM" {
                        return true;
                    }
                    off += 8 + size + (size & 1);
                }
            }
            false
        }
        "png" => data.windows(4).any(|w| w == b"acTL"),
        _ => false,
    }
}

// ---------- 无损模式（默认压缩） ----------

fn compress_lossless(
    path: &str,
    opts: &CompressOptions,
    reserved: &std::sync::Mutex<Vec<String>>,
) -> Result<(u64, Option<String>), String> {
    let ext = file_ext(path);
    let data = std::fs::read(long_path(Path::new(path))).map_err(|e| format!("读取失败: {e}"))?;
    let data_len = data.len();

    let (out_bytes, out_ext): (Vec<u8>, &str) = match ext.as_str() {
        "png" => {
            let png_opts = oxipng::Options::max_compression();
            let optimized = oxipng::optimize_from_memory(&data, &png_opts)
                .map_err(|e| format!("PNG 优化失败: {e}"))?;
            (optimized, "png")
        }
        "webp" => {
            // 动图 WebP 守卫：解码管线只出首帧，重编码会把动图覆盖成静态图
            if is_multiframe_container("webp", &data) {
                return Err("动图 WebP 已跳过：重编码会丢失动画帧变成静态图".into());
            }
            let (img, icc) = decode_image_upright(&data)?;
            let rgba = img.to_rgba8();
            let out = encode_webp(&rgba, 100, true, icc.as_deref())?;
            (out, "webp")
        }
        "jpg" | "jpeg" => {
            // JPEG 无真无损，用 q100 尽量接近无损；若反而变大由下方兜底保留原文件。
            // 输出扩展名必须与输入保持一致：若 .jpeg 一律返回 "jpg"，下面
            // `out_ext == ext` 的兜底永不相等 → 「没更小就保留原文件」被完全跳过，
            // 结果原 .jpeg 原封不动、目录里却多出一个 .jpg，磁盘反而变大，
            // 而界面仍按新文件体积报「已省 X%」。
            let (img, icc) = decode_image_upright(&data)?;
            let rgb = flatten_to_rgb(&img);
            let out = encode_jpeg(&rgb, 100, icc.as_deref())?;
            (out, ext.as_str())
        }
        "gif" => {
            // GIF 无损重编码：256 色调色板，取更小者兜底（不会变大）
            let out = compress_gif(&data, 256, None, None)?;
            (out, "gif")
        }
        _ => {
            // bmp / ico / svg：暂不优化，原样返回
            (data, ext.as_str())
        }
    };

    // 兜底：同格式重编码时，若结果没更小，则保留原文件（避免「越压越大」）
    // jpg / jpeg 必须按同一格式比较，否则 .jpeg 输入永远走不到这里
    if norm_ext(out_ext) == norm_ext(&ext) && out_bytes.len() >= data_len {
        return Ok((data_len as u64, None));
    }

    let backup = backup_if_needed(path, opts)?;
    let out_path = output_path(path, opts, out_ext, reserved)?;
    atomic_write(&out_path, &out_bytes)?;
    Ok((out_bytes.len() as u64, backup))
}

// ---------- 自定义 / 指定大小模式（重编码） ----------

fn compress_with_reencode(
    path: &str,
    opts: &CompressOptions,
    reserved: &std::sync::Mutex<Vec<String>>,
) -> Result<(u64, Option<String>), String> {
    let ext = file_ext(path);
    let target = resolve_format(path, &opts.format);

    // GIF 保持原格式：用颜色量化压缩（减少调色板色数），色数随压缩级别变化
    if ext == "gif" && target == "keep" {
        let data = std::fs::read(long_path(Path::new(path))).map_err(|e| format!("读取失败: {e}"))?;
        let data_len = data.len();
        let colors = gif_colors_for_quality(&opts.quality);
        let out = compress_gif(&data, colors, opts.max_width, opts.max_height)?;
        // compress_gif 内部已兜底：未变小会返回原数据，此时跳过备份与写入
        if out.len() >= data_len {
            return Ok((data_len as u64, None));
        }
        let backup = backup_if_needed(path, opts)?;
        let out_path = output_path(path, opts, "gif", reserved)?;
        atomic_write(&out_path, &out)?;
        return Ok((out.len() as u64, backup));
    }

    // 「keep」落到此处说明是 bmp/ico 等无法重编码的格式（jpg/png/webp 已被解析为具体格式）。
    // 「压缩至指定大小」模式下原样返回 + 状态 done + 提示「已是最佳」会让用户以为目标已生效，
    // 实际上目标被完全忽略 —— 如实报错说明不支持。
    if target == "keep" {
        return Err("该格式（BMP/ICO 等）不支持重编码，无法压缩至指定大小".into());
    }

    let data = std::fs::read(long_path(Path::new(path))).map_err(|e| format!("读取失败: {e}"))?;
    let data_len = data.len();
    // 多帧容器守卫：仅「保持原格式重编码」时拦截——动图 WebP/APNG 重编码只出首帧，
    // 会被静默覆盖成静态图。转其他格式（如 WebP→JPEG）时静态输出是目标格式的固有语义
    if norm_ext(&ext) == norm_ext(&target) && is_multiframe_container(&ext, &data) {
        return Err("动图文件已跳过：保持原格式重编码会丢失动画帧变成静态图".into());
    }
    let (img, icc) = decode_image_upright(&data)?;
    // 16 位深输入（16-bit PNG）在「保持 PNG 格式」时不能处理：任何重编码都要降到 8 位，
    // 这是用户没要求的不可逆画质损失（高光/暗部出现色带）；而 8 位结果几乎总比 16 位小，
    // 下面「没更小就保留原文件」的兜底便不会触发 → 直接把原图覆盖掉。
    // 这里跳过并如实说明，不动原文件。转 JPEG / WebP 不受此限（那两种格式本身即 8 位）。
    if target == "png"
        && matches!(
            img.color(),
            image::ColorType::Rgb16 | image::ColorType::Rgba16
        )
    {
        return Err("16 位深图片已跳过：保持 PNG 会不可逆地降为 8 位（高光/暗部出现色带）".into());
    }
    let img = resize_image(img, opts);

    let (out_bytes, out_ext): (Vec<u8>, &str) = if opts.mode == "target" {
        encode_to_target(&img, target, opts, icc.as_deref())?
    } else {
        let q = quality_value(&opts.quality);
        let (b, e) = encode(&img, q, target, icc.as_deref())?;
        (b, e)
    };

    // 兜底：同格式重编码时，若结果没更小，则保留原文件（避免「越压越大」）
    // jpg / jpeg 必须按同一格式比较，否则 .jpeg 输入永远走不到这里
    if norm_ext(out_ext) == norm_ext(&ext) && out_bytes.len() >= data_len {
        return Ok((data_len as u64, None));
    }

    let backup = backup_if_needed(path, opts)?;
    let out_path = output_path(path, opts, out_ext, reserved)?;
    atomic_write(&out_path, &out_bytes)?;
    Ok((out_bytes.len() as u64, backup))
}

// ---------- 编码 ----------

fn encode(
    img: &image::DynamicImage,
    quality: u8,
    target: &str,
    icc: Option<&[u8]>,
) -> Result<(Vec<u8>, &'static str), String> {
    match target {
        "jpeg" => {
            // 白底合成：JPEG 无 alpha，直接丢 alpha 会让透明区呈黑/杂色
            let rgb = flatten_to_rgb(img);
            // icc 透传：转 JPEG 时保留原色彩空间描述，避免宽色域照片偏色。
            // PNG 分支暂不写回（需要 png crate 的 chunk 级 API），
            // 输出按 sRGB 解释，属已知限制。
            let out = encode_jpeg(&rgb, quality, icc)?;
            Ok((out, "jpg"))
        }
        "png" => {
            let rgba = img.to_rgba8();
            let mut buf = Vec::new();
            let enc = image::codecs::png::PngEncoder::new(&mut buf);
            enc.write_image(rgba.as_raw(), rgba.width(), rgba.height(), image::ExtendedColorType::Rgba8)
                .map_err(|e| format!("PNG 编码失败: {e}"))?;
            // PNG 为无损格式：把 quality 映射为 oxipng 压缩级别（0-6），
            // 让自定义模式的"压缩级别"真正生效（否则 quality 被忽略）
            let level: u8 = match quality {
                90..=100 => 6,
                75..=89 => 4,
                _ => 2,
            };
            let opts = oxipng::Options::from_preset(level);
            let optimized = oxipng::optimize_from_memory(&buf, &opts)
                .map_err(|e| format!("PNG 优化失败: {e}"))?;
            Ok((optimized, "png"))
        }
        "webp" => {
            let rgba = img.to_rgba8();
            let out = encode_webp(&rgba, quality, false, icc)?;
            Ok((out, "webp"))
        }
        _ => Err(format!("不支持的输出格式: {target}")),
    }
}

/// 透明图转 JPEG 前与白底合成：直接 to_rgb8() 只丢 alpha、不做底色合成，
/// 透明区域的 RGB 是未定义残留（常呈黑/杂色），JPEG 又没有 alpha 通道可救。
fn flatten_to_rgb(img: &image::DynamicImage) -> image::RgbImage {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = image::RgbImage::new(w, h);
    for (dst, px) in out.pixels_mut().zip(rgba.pixels()) {
        let a = px[3] as u32;
        let blend = |fg: u8| -> u8 { ((fg as u32 * a + 255 * (255 - a)) / 255) as u8 };
        *dst = image::Rgb([blend(px[0]), blend(px[1]), blend(px[2])]);
    }
    out
}

fn encode_jpeg(rgb: &image::RgbImage, quality: u8, icc: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let (w, h) = rgb.dimensions();
    let mut comp = mozjpeg::Compress::new(mozjpeg::ColorSpace::JCS_RGB);
    comp.set_size(w as usize, h as usize);
    comp.set_quality(quality as f32);
    comp.set_optimize_scans(true);

    let mut out = Vec::new();
    let mut started = comp.start_compress(&mut out).map_err(|e| e.to_string())?;
    // 写回 ICC：宽色域照片转换后颜色才不会偏移（不写则一律按 sRGB 解释而整体偏色）
    if let Some(p) = icc {
        started.write_icc_profile(p);
    }

    let raw = rgb.as_raw();
    let mut y = 0usize;
    while y < h as usize {
        let start = y * w as usize * 3;
        let end = start + w as usize * 3;
        started.write_scanlines(&raw[start..end]).map_err(|e| e.to_string())?;
        y += 1;
    }
    started.finish().map_err(|e| e.to_string())?;
    Ok(out)
}

fn encode_webp(
    rgba: &image::RgbaImage,
    quality: u8,
    lossless: bool,
    icc: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let encoder = webp::Encoder::from_rgba(rgba.as_raw(), rgba.width(), rgba.height());
    let mem = if lossless {
        encoder.encode_lossless()
    } else {
        encoder.encode(quality as f32)
    };
    let out = mem.to_vec();
    match icc {
        // 无 ICC（或空）直接返回；宽色域图必须嵌入，否则被按 sRGB 解释而整体偏色
        Some(p) if !p.is_empty() => embed_icc_in_webp(out, p, rgba.width(), rgba.height()),
        _ => Ok(out),
    }
}

/// 把 ICC 色彩描述嵌入 WebP 的 RIFF 容器（extended format）。
/// webp crate 的 Encoder 未暴露 ICC 写入，标准途径就是在容器层提供
/// VP8X chunk（flags 置 ICC 位、声明画布尺寸）+ ICCP chunk，图像数据
/// chunk（VP8/VP8L）原样保留。与 JPEG 的 write_icc_profile 同一目的：
/// AdobeRGB / Display P3 等宽色域图不带 ICC 会被解码端按 sRGB 解释而偏色。
fn embed_icc_in_webp(webp: Vec<u8>, icc: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    if webp.len() < 12 || &webp[0..4] != b"RIFF" || &webp[8..12] != b"WEBP" {
        return Err("WebP 容器异常，无法写入 ICC".into());
    }
    let chunks = &webp[12..];
    if chunks.len() < 8 {
        return Err("WebP chunk 异常，无法写入 ICC".into());
    }
    let first_fourcc = [chunks[0], chunks[1], chunks[2], chunks[3]];
    let first_size = u32::from_le_bytes([chunks[4], chunks[5], chunks[6], chunks[7]]) as usize;

    let mut out: Vec<u8> = Vec::with_capacity(webp.len() + icc.len() + 32);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&[0u8; 4]); // RIFF 总大小占位，最后回填
    out.extend_from_slice(b"WEBP");

    let tail_start = if first_fourcc == *b"VP8X" {
        // 已是 extended 格式：复用原 VP8X，仅置 ICC 标志位（bit5, 0x20）
        let total = 8 + first_size + (first_size & 1);
        if first_size < 10 || chunks.len() < total {
            return Err("WebP VP8X chunk 异常，无法写入 ICC".into());
        }
        let mut vp8x = chunks[..total].to_vec();
        vp8x[8] |= 0x20;
        out.extend_from_slice(&vp8x);
        total
    } else {
        // simple 格式（webp crate 的输出）：新建 VP8X。
        // 画布尺寸字段为「宽高-1」的 24 位小端；本程序图片宽高上限远小于 2^24。
        let wm = width.saturating_sub(1);
        let hm = height.saturating_sub(1);
        if wm >= 1 << 24 || hm >= 1 << 24 {
            return Err("图片尺寸超出 WebP 容器上限，无法写入 ICC".into());
        }
        out.extend_from_slice(b"VP8X");
        out.extend_from_slice(&10u32.to_le_bytes()); // VP8X payload 恒为 10 字节
        out.push(0x20); // flags: 含 ICC
        out.extend_from_slice(&[0u8; 3]); // reserved
        out.push(wm as u8);
        out.push((wm >> 8) as u8);
        out.push((wm >> 16) as u8);
        out.push(hm as u8);
        out.push((hm >> 8) as u8);
        out.push((hm >> 16) as u8);
        0
    };

    // ICCP chunk（payload 奇数长度时按 RIFF 规则补 1 字节对齐）
    out.extend_from_slice(b"ICCP");
    out.extend_from_slice(&(icc.len() as u32).to_le_bytes());
    out.extend_from_slice(icc);
    if icc.len() & 1 == 1 {
        out.push(0);
    }
    out.extend_from_slice(&chunks[tail_start..]);

    let riff_size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&riff_size.to_le_bytes());
    Ok(out)
}

/// 解析原 GIF 的循环次数：NETSCAPE2.0 应用扩展子块（0x03 0x01 + 两字节小端，0=无限）。
/// 找不到该扩展（只播一次的 GIF）返回 None。该扩展格式固定，模式匹配即可。
fn gif_source_repeat(data: &[u8]) -> Option<u16> {
    let pos = data.windows(11).position(|w| w == b"NETSCAPE2.0")?;
    let tail = &data[(pos + 11)..(pos + 11 + 8).min(data.len())];
    for i in 0..tail.len().saturating_sub(3) {
        if tail[i] == 0x03 && tail[i + 1] == 0x01 {
            return Some(u16::from_le_bytes([tail[i + 2], tail[i + 3]]));
        }
    }
    None
}

/// GIF 压缩：解码 →（可选逐帧缩放）→ NeuQuant 调色板量化 → 重编码，取更小者兜底（不会变大）。
/// max_colors 为目标色数；max_width/max_height 为可选最大宽高（等比缩放，留空不限制）。
fn compress_gif(
    data: &[u8],
    max_colors: usize,
    max_width: Option<u32>,
    max_height: Option<u32>,
) -> Result<Vec<u8>, String> {
    use std::borrow::Cow;

    use color_quant::NeuQuant;
    use gif::{ColorOutput, DecodeOptions, DisposalMethod, Encoder, Frame, Repeat};

    let cursor = Cursor::new(data);
    let mut options = DecodeOptions::new();
    options.set_color_output(ColorOutput::RGBA);
    let mut decoder = options.read_info(cursor).map_err(|e| format!("GIF 解码失败: {e}"))?;
    let cw = decoder.width() as u32;
    let ch = decoder.height() as u32;
    let (nw, nh) = compute_size(cw, ch, max_width, max_height);
    let need_resize = nw != cw || nh != ch;

    // 逐帧合成完整画布（正确处理局部帧的 top/left 偏移），再缩放、采样
    struct RawFrame {
        rgba: Vec<u8>,
        delay: u16,
        dispose: DisposalMethod,
    }
    let mut frames: Vec<RawFrame> = Vec::new();
    let mut sample: Vec<u8> = Vec::new();
    let mut has_alpha = false;
    // 全帧累计内存（缩放后尺寸计）：超上限立即放弃，防止多帧大 GIF 拖垮进程
    let mut frames_total_bytes: usize = 0;

    // 画布字节数必须在 usize 上做 checked 运算并设上限：cw/ch 来自 GIF 头部（u16，
    // 最大 65535），而 gif crate 的 read_info 不校验尺寸，一个百余字节的畸形文件
    // 就能声明 46341×46341 —— 4×46341² = 8589953124 在 u32 里回绕成 18532，
    // 画布只有 18KB，但下面叠加分支的边界检查与索引仍按真实尺寸算，必然越界 panic。
    let canvas_bytes = (cw as usize)
        .checked_mul(ch as usize)
        .and_then(|v| v.checked_mul(4))
        .filter(|&v| v <= MAX_INPUT_BYTES as usize)
        .ok_or_else(|| format!("GIF 画布尺寸异常：{cw}×{ch}，已跳过"))?;
    let mut canvas: Vec<u8> = vec![0u8; canvas_bytes];

    while let Some(f) = decoder.read_next_frame().map_err(|e| format!("GIF 读帧失败: {e}"))? {
        let fw = f.width as u32;
        let fh = f.height as u32;
        let left = f.left as u32;
        let top = f.top as u32;

        // 叠加前快照：dispose=Previous 时需把画布恢复为「本帧叠加前」的状态（而非清零）
        let prev_canvas: Option<Vec<u8>> = if f.dispose == DisposalMethod::Previous {
            Some(canvas.clone())
        } else {
            None
        };

        // 把帧像素画到画布（非透明像素覆盖）
        if fw == cw && fh == ch && left == 0 && top == 0 {
            for (dst, px) in canvas.chunks_mut(4).zip(f.buffer.chunks(4)) {
                if px[3] > 0 {
                    dst.copy_from_slice(px);
                }
            }
        } else {
            for y in 0..fh {
                for x in 0..fw {
                    let si = ((y * fw + x) * 4) as usize;
                    let px = &f.buffer[si..si + 4];
                    if px[3] == 0 {
                        continue;
                    }
                    let (dy, dx) = (top + y, left + x);
                    if dy < ch && dx < cw {
                        let di = ((dy * cw + dx) * 4) as usize;
                        canvas[di..di + 4].copy_from_slice(px);
                    }
                }
            }
        }

        // 当前完整帧 = 画布副本（如需则缩放）
        let mut frame_rgba = canvas.clone();
        if need_resize {
            frame_rgba = resize_rgba(&frame_rgba, cw, ch, nw, nh);
        }
        // 采样非透明像素供量化
        let step = (frame_rgba.len() / 4 / 50_000).max(1);
        for px in frame_rgba.chunks(4).step_by(step) {
            if px[3] < 128 {
                has_alpha = true;
            } else {
                sample.extend_from_slice(px);
            }
        }
        frames.push(RawFrame { rgba: frame_rgba, delay: f.delay, dispose: f.dispose });
        frames_total_bytes = frames_total_bytes.saturating_add(frames.last().map(|f| f.rgba.len()).unwrap_or(0));
        if frames_total_bytes > MAX_GIF_FRAMES_BYTES {
            return Err(format!(
                "GIF 帧数过多（全部帧的像素内存超过 {} MB），已跳过该文件",
                MAX_GIF_FRAMES_BYTES / 1024 / 1024
            ));
        }

        // 处理 disposal：Background 清空为透明；Previous 恢复叠加前的画布（避免错误透明/残影）
        if f.dispose == DisposalMethod::Background || f.dispose == DisposalMethod::Previous {
            let restore = if f.dispose == DisposalMethod::Previous {
                prev_canvas.as_deref()
            } else {
                None
            };
            for y in 0..fh {
                for x in 0..fw {
                    let (dy, dx) = (top + y, left + x);
                    if dy < ch && dx < cw {
                        let di = ((dy * cw + dx) * 4) as usize;
                        match restore {
                            Some(prev) => canvas[di..di + 4].copy_from_slice(&prev[di..di + 4]),
                            None => canvas[di..di + 4].fill(0),
                        }
                    }
                }
            }
        }
    }

    if frames.is_empty() || sample.is_empty() {
        return Ok(data.to_vec());
    }

    // 颜色量化（NeuQuant 要求 colors >= 64）
    // ⚠️ 上限注意：有透明时索引 0 已被透明占位，量化色最多 255 色，否则调色板 257 色
    // 超过 GIF 格式上限 256，编码会失败/写出非法文件
    let colors = max_colors.clamp(64, if has_alpha { 255 } else { 256 });
    let nq = NeuQuant::new(10, colors, &sample);
    let map = nq.color_map_rgb(); // colors * 3

    // 构建全局调色板：有透明则索引 0 作为透明占位，其余为量化色；再补齐到 2 的幂
    let mut palette: Vec<u8> = Vec::new();
    let idx_offset: u8 = if has_alpha { 1 } else { 0 };
    if has_alpha {
        palette.extend_from_slice(&[0, 0, 0]);
    }
    palette.extend_from_slice(&map);
    let mut target = 2usize;
    while target < palette.len() / 3 {
        target *= 2;
    }
    if target > 256 {
        target = 256;
    }
    while palette.len() / 3 < target {
        let n = palette.len();
        palette.push(palette[n - 3]);
        palette.push(palette[n - 2]);
        palette.push(palette[n - 1]);
    }
    let color_count = palette.len() / 3;

    // 重新编码
    let mut out = Vec::new();
    {
        let mut encoder = Encoder::new(&mut out, nw as u16, nh as u16, &palette)
            .map_err(|e| format!("GIF 编码失败: {e}"))?;
        if frames.len() > 1 {
            // 透传原文件的循环语义：此前一律 Infinite，会把「只播一次」的 GIF 静默改成循环。
            // 不调用 set_repeat 即不写 NETSCAPE 扩展 = 播放一次
            match gif_source_repeat(data) {
                Some(0) => {
                    encoder.set_repeat(Repeat::Infinite).map_err(|e| format!("GIF 设置循环失败: {e}"))?;
                }
                Some(n) => {
                    encoder.set_repeat(Repeat::Finite(n)).map_err(|e| format!("GIF 设置循环失败: {e}"))?;
                }
                None => {}
            }
        }
        for fr in &frames {
            let mut indices = Vec::with_capacity(fr.rgba.len() / 4);
            for px in fr.rgba.chunks(4) {
                if px[3] < 128 {
                    indices.push(0);
                } else {
                    let idx = nq.index_of(px) as u8 + idx_offset;
                    indices.push(idx.min((color_count - 1) as u8));
                }
            }
            let mut frame = Frame::default();
            frame.width = nw as u16;
            frame.height = nh as u16;
            frame.delay = fr.delay;
            frame.dispose = fr.dispose;
            frame.transparent = if has_alpha { Some(0) } else { None };
            frame.buffer = Cow::Owned(indices);
            encoder.write_frame(&frame).map_err(|e| format!("GIF 写帧失败: {e}"))?;
        }
    }

    if out.len() < data.len() {
        Ok(out)
    } else {
        Ok(data.to_vec())
    }
}

/// RGBA 像素缩放（Lanczos3，高质量）
fn resize_rgba(rgba: &[u8], w: u32, h: u32, nw: u32, nh: u32) -> Vec<u8> {
    let img = image::RgbaImage::from_raw(w, h, rgba.to_vec()).unwrap_or_else(|| image::RgbaImage::new(w, h));
    image::imageops::resize(&img, nw.max(1), nh.max(1), image::imageops::FilterType::Lanczos3).into_raw()
}

/// 压缩级别 → GIF 目标色数
fn gif_colors_for_quality(q: &str) -> usize {
    match q {
        "lossless" => 256,
        "high" => 192,
        "balanced" => 128,
        "compressed" => 64,
        _ => 128,
    }
}

/// 指定大小：二分搜索（有损格式）
fn encode_to_target(
    img: &image::DynamicImage,
    target: &str,
    opts: &CompressOptions,
    icc: Option<&[u8]>,
) -> Result<(Vec<u8>, &'static str), String> {
    let target_bytes = opts.target_bytes.unwrap_or(200 * 1024);
    let ext: &'static str = match target {
        "webp" => "webp",
        "png" => "png",
        _ => "jpg",
    };
    let fixed_quality = quality_value(&opts.quality);

    if opts.strategy == "quality_first" {
        // 保证画质：固定较高画质，逐步缩小尺寸
        let mut scale = 1.0f64;
        let mut last: Option<Vec<u8>> = None;
        for _ in 0..6 {
            let nw = ((img.width() as f64) * scale).round() as u32;
            let nh = ((img.height() as f64) * scale).round() as u32;
            // 下限 16px（且不放大）：此前兜底会 resize 到 1×1，目标填小了就把整张图毁掉
            let nw = nw.max(16).min(img.width());
            let nh = nh.max(16).min(img.height());
            let resized = img.resize_exact(nw, nh, image::imageops::FilterType::Lanczos3);
            let (b, _) = encode(&resized, fixed_quality, target, icc)?;
            if (b.len() as u64) <= target_bytes {
                return Ok((b, ext));
            }
            last = Some(b);
            scale *= 0.78;
        }
        // 兜底：返回最小档缩放结果（而非 1×1）。目标过小时如实给出"尽力"的结果，
        // 前端会按新大小显示，用户可自行调大目标重压。
        let b = match last {
            Some(b) => b,
            None => encode(img, fixed_quality, target, icc)?.0,
        };
        Ok((b, ext))
    } else {
        // 保证宽高：固定尺寸，二分搜索质量
        // PNG 等无损格式 encode 忽略 quality（b.len() 恒定），二分搜索无效且无法真正压到目标大小，
        // 直接编码一次返回（size_first 模式下结果等同），避免无效搜索
        if target == "png" {
            let (b, _) = encode(img, fixed_quality, target, icc)?;
            return Ok((b, ext));
        }
        let mut lo = 10u8;
        let mut hi = 95u8;
        let mut best: Option<Vec<u8>> = None;
        for _ in 0..6 {
            let mid = (lo + hi) / 2;
            let (b, _) = encode(img, mid, target, icc)?;
            if (b.len() as u64) <= target_bytes {
                best = Some(b);
                lo = mid + 1;
            } else {
                hi = mid - 1;
            }
            if lo > hi {
                break;
            }
        }
        let b = match best {
            Some(b) => b,
            None => encode(img, 10, target, icc).map(|(b, _)| b)?,
        };
        Ok((b, ext))
    }
}

// ---------- 工具函数 ----------

fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

fn file_ext(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// jpeg / jpg 是同一种格式的两个扩展名，比较格式时必须归一。
/// 否则输入 `.jpeg` 时 `out_ext("jpg")` 与 `ext("jpeg")` 永远不等：
/// 「同格式没更小就保留原文件」的兜底彻底失效，输出还会被另存成 `photo.jpg`
/// 副本 —— 原文件一个字节没动，界面却报「压缩完成」并提示「已备份·可还原」。
fn norm_ext(e: &str) -> &str {
    if e.eq_ignore_ascii_case("jpeg") {
        "jpg"
    } else {
        e
    }
}

fn quality_value(q: &str) -> u8 {
    match q {
        "lossless" => 100,
        "high" => 88,
        "balanced" => 75,
        "compressed" => 60,
        _ => 75,
    }
}

/// 解析输出格式。
/// 注意 "keep" 语义：对 jpg/jpeg/png/webp 会解析为对应具体格式并走「同格式重编码」，
/// 仅 bmp/ico/svg（及其它无对应编码器的格式）才真正"原样保留"；调用方据此区分。
fn resolve_format(path: &str, format_opt: &str) -> &'static str {
    match format_opt {
        "jpeg" => "jpeg",
        "png" => "png",
        "webp" => "webp",
        _ => match file_ext(path).as_str() {
            "jpg" | "jpeg" => "jpeg",
            "png" => "png",
            "webp" => "webp",
            _ => "keep",
        },
    }
}

fn resize_image(img: image::DynamicImage, opts: &CompressOptions) -> image::DynamicImage {
    let (w, h) = img.dimensions();
    let (nw, nh) = compute_size(w, h, opts.max_width, opts.max_height);
    if nw == w && nh == h {
        img
    } else {
        img.resize_exact(nw, nh, image::imageops::FilterType::Lanczos3)
    }
}

fn compute_size(w: u32, h: u32, max_w: Option<u32>, max_h: Option<u32>) -> (u32, u32) {
    let mut nw = w;
    let mut nh = h;
    if let Some(mw) = max_w {
        if nw > mw {
            nh = ((nh as f64 * mw as f64) / nw as f64).round() as u32;
            nw = mw;
        }
    }
    if let Some(mh) = max_h {
        if nh > mh {
            nw = ((nw as f64 * mh as f64) / nh as f64).round() as u32;
            nh = mh;
        }
    }
    (nw.max(1), nh.max(1))
}

fn backup_if_needed(path: &str, opts: &CompressOptions) -> Result<Option<String>, String> {
    if !opts.backup {
        return Ok(None);
    }
    // 「指定目录」模式不备份：源文件压根没被改动，备份留在源目录也无从还原，
    // 只会产生孤儿备份并让 UI 显示「已备份可还原」（还原到源目录毫无意义）
    if opts.output_dir.is_some() {
        return Ok(None);
    }
    let orig = Path::new(path);
    let stem = orig.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = orig.extension().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let backup_dir = orig.parent().unwrap_or_else(|| Path::new(".")).join("backup");
    std::fs::create_dir_all(long_path(&backup_dir)).map_err(|e| format!("创建备份目录失败: {e}"))?;
    // 毫秒级时间戳：秒级会在同秒处理多个同名文件（不同目录）时互相覆盖备份
    let ts = backup_timestamp();
    let backup_name = if ext.is_empty() {
        format!("{stem}_{ts}")
    } else {
        format!("{stem}_{ts}.{ext}")
    };
    let backup_path = backup_dir.join(backup_name);
    std::fs::copy(long_path(Path::new(orig)), long_path(&backup_path)).map_err(|e| format!("备份失败: {e}"))?;
    Ok(Some(backup_path.to_string_lossy().to_string()))
}

/// 备份文件名时间戳：Unix 毫秒 + 进程号。无需 chrono 依赖，同毫秒并发处理同名文件也不会撞名。
fn backup_timestamp() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    format!("{millis}-{}", std::process::id())
}

fn format_mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0)
}

/// 原子写：先写同目录临时文件再 rename 替换，避免落盘中途失败（磁盘满/中断）损坏或丢失原文件。
/// rename 失败一律报错，**绝不回退为直接覆盖写**：临时文件就建在目标同目录（同一卷），
/// 跨盘符根本不可能发生，rename 失败的真实原因通常是目标文件被占用
/// （资源管理器预览、Photoshop、网盘同步客户端都会锁文件）、被杀毒扫描或只读。
/// 此时若降级为 `fs::write(&lp, …)`，会先 create + truncate 原文件，磁盘中途写满就
/// 把用户原图截断破坏，而唯一安全的临时副本又已在上一行被删掉 —— 不可恢复。
fn atomic_write(out: &Path, bytes: &[u8]) -> Result<(), String> {
    let lp = long_path(out);
    if let Some(parent) = lp.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
        }
    }
    // 临时名必须唯一：同目录的 a.jpg 与 a.png 若都落到 a.tmp（with_extension 的同名陷阱），
    // 并发下两张图会互抢同一个临时文件，最终把另一张的内容 rename 到本文件路径上，损坏用户原图。
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let tmp_name = format!(".litepic-{}-{}-{}.tmp", std::process::id(), stamp, seq);
    let tmp = lp
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .join(tmp_name);
    std::fs::write(&tmp, bytes).map_err(|e| format!("写入临时文件失败: {e}"))?;
    if let Err(e) = std::fs::rename(&tmp, &lp) {
        // 清掉半成品临时文件，避免在用户目录留垃圾；原文件保持未被触碰
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "替换目标文件失败（原文件未被改动，请关闭正在占用该文件的程序后重试）: {e}"
        ));
    }
    Ok(())
}

/// reserved：本次压缩批次内已占用的输出路径（见 compress 中的说明），用于避免同批同名文件互相覆盖
fn output_path(
    path: &str,
    opts: &CompressOptions,
    new_ext: &str,
    reserved: &std::sync::Mutex<Vec<String>>,
) -> Result<PathBuf, String> {
    let orig = Path::new(path);
    let stem = orig.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    match &opts.output_dir {
        Some(dir) => {
            std::fs::create_dir_all(long_path(Path::new(dir))).map_err(|e| format!("创建输出目录失败: {e}"))?;
            // 不同目录的同名文件输出到同一目录会互相覆盖；并行写入时 exists 检查与 write 非原子，
            // 用「本批次已预约路径集合 + 锁」保证每个输出名唯一，避免后写覆盖先写导致文件丢失。
            let mut reserved = reserved.lock().unwrap();
            let mut p = Path::new(dir).join(format!("{stem}.{new_ext}"));
            let mut n = 1;
            let mut pstr = p.to_string_lossy().to_string();
            // 防覆盖：除本批次预约外，磁盘上已存在的同名目标也要避开 ——
            // 「指定目录」里可能躺着用户的同名文件（或上一轮换格式的产物之外的文件），
            // 静默覆盖等于销毁用户数据。跨批次重跑会产生 _1/_2 副本，属可接受代价。
            while reserved.contains(&pstr) || long_path(&p).exists() {
                p = Path::new(dir).join(format!("{stem}_{n}.{new_ext}"));
                pstr = p.to_string_lossy().to_string();
                n += 1;
            }
            reserved.push(pstr);
            Ok(p)
        }
        None => {
            let orig_ext = orig.extension().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
            // 归一后再比：原文件是 .jpeg 而输出扩展名为 .jpg 时仍需原地替换，
            // 否则会多出一个同内容的 photo.jpg 副本
            if norm_ext(&orig_ext) == norm_ext(new_ext) {
                Ok(orig.to_path_buf())
            } else {
                // 防覆盖（P0）：换格式输出（如 a.png → a.jpg）时目标路径上可能已有
                // 用户的同名文件，直接 atomic_write 等于静默销毁它，且原图 a.png 的
                // 备份救不了被毁掉的 a.jpg。自动加 _1 序号避开；原地替换
                // （扩展名归一相等）不受影响 —— 那有备份兜底，属预期语义。
                let mut p = orig.with_file_name(format!("{stem}.{new_ext}"));
                let mut n = 1;
                while long_path(&p).exists() {
                    p = orig.with_file_name(format!("{stem}_{n}.{new_ext}"));
                    n += 1;
                }
                Ok(p)
            }
        }
    }
}

// ---------- 单元测试 ----------
// 覆盖点刻意挑「曾出过事」或「一改就静默错」的纯逻辑：扩展名归一（.jpeg/.jpg）、
// 尺寸计算（除零/0 宽高会让 image 崩溃）、输出路径去重（同批同名互相覆盖）、
// 扫描跳过 backup 目录（备份无限膨胀）等。
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 每个测试独占的临时目录（进程号+纳秒，避免并发/重跑互相干扰）
    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "litepic_test_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 生成一张真实 PNG（随机噪点，避免纯色被优化成极小文件导致断言失真）
    fn sample_png(w: u32, h: u32) -> Vec<u8> {
        let mut img = image::RgbaImage::new(w, h);
        let mut s: u32 = 0x1234_5678;
        for y in 0..h {
            for x in 0..w {
                s = s.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let v = (s >> 16) as u8;
                img.put_pixel(x, y, image::Rgba([v, (v / 2).max(1), 255 - v, 255]));
            }
        }
        let mut buf: Vec<u8> = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .unwrap();
        buf
    }

    #[test]
    fn multiframe_container_detection() {
        // APNG：acTL chunk 存在即动图；普通 PNG 无
        let apng = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x08acTL\x00\x00\x00\x01";
        assert!(is_multiframe_container("png", apng));
        assert!(!is_multiframe_container("png", b"\x89PNG\r\n\x1a\n\x00\x00\x00\x00IEND"));
        // 动图 WebP：RIFF/WEBP 容器内 VP8X 的 animation 位（flags bit1, 0x02）
        let mut webp: Vec<u8> = Vec::new();
        webp.extend_from_slice(b"RIFF");
        webp.extend_from_slice(&36u32.to_le_bytes());
        webp.extend_from_slice(b"WEBP");
        webp.extend_from_slice(b"VP8X");
        webp.extend_from_slice(&10u32.to_le_bytes());
        webp.push(0x02); // animation 位
        webp.extend_from_slice(&[0u8; 13]);
        assert!(is_multiframe_container("webp", &webp));
        webp[12 + 8] = 0x00; // 清掉 animation 位 → 静态图
        assert!(!is_multiframe_container("webp", &webp));
        assert!(!is_multiframe_container("webp", b"RIFF\x00\x00\x00\x00"));
        assert!(!is_multiframe_container("jpg", apng));
    }

    #[test]
    fn norm_ext_merges_jpeg_into_jpg() {
        // 归一失效会让 .jpeg 输入被另存成 .jpg 副本，原文件没变却报「压缩完成」
        assert_eq!(norm_ext("jpeg"), "jpg");
        assert_eq!(norm_ext("JPEG"), "jpg");
        assert_eq!(norm_ext("Jpeg"), "jpg");
        assert_eq!(norm_ext("jpg"), "jpg");
        assert_eq!(norm_ext("png"), "png");
        assert_eq!(norm_ext(""), "");
    }

    #[test]
    fn file_ext_is_lowercased_and_empty_when_absent() {
        assert_eq!(file_ext("C:\\dir\\A.PNG"), "png");
        assert_eq!(file_ext("a.jpeg"), "jpeg");
        assert_eq!(file_ext("noext"), "");
        assert_eq!(file_name("C:\\dir\\a.png"), "a.png");
        assert_eq!(file_name("noext"), "noext");
    }

    #[test]
    fn quality_value_maps_known_levels_with_fallback() {
        assert_eq!(quality_value("lossless"), 100);
        assert_eq!(quality_value("high"), 88);
        assert_eq!(quality_value("balanced"), 75);
        assert_eq!(quality_value("compressed"), 60);
        // 未知档位必须落在默认档，不能返回 0（会编码出空/损坏文件）
        assert_eq!(quality_value("天知道"), 75);
    }

    #[test]
    fn resolve_format_prefers_explicit_then_ext_then_keep() {
        assert_eq!(resolve_format("a.png", "jpeg"), "jpeg");
        assert_eq!(resolve_format("a.png", "png"), "png");
        assert_eq!(resolve_format("a.png", "keep"), "png");
        assert_eq!(resolve_format("a.JPEG", "keep"), "jpeg");
        assert_eq!(resolve_format("a.webp", "keep"), "webp");
        // 无对应编码器的格式必须 keep（原样保留），不能强行转码
        assert_eq!(resolve_format("a.bmp", "keep"), "keep");
        assert_eq!(resolve_format("a.ico", "keep"), "keep");
    }

    #[test]
    fn compute_size_keeps_aspect_and_never_returns_zero() {
        assert_eq!(compute_size(4000, 3000, Some(1000), None), (1000, 750));
        assert_eq!(compute_size(3000, 4000, None, Some(1000)), (750, 1000));
        // 不放大：比限制小就原样返回
        assert_eq!(compute_size(100, 50, Some(200), None), (100, 50));
        assert_eq!(compute_size(100, 50, None, None), (100, 50));
        // 极端比例下宽高必须至少为 1：0 会让 resize_exact 直接 panic
        let (w, h) = compute_size(1, 100_000, Some(1), Some(1));
        assert!(w >= 1 && h >= 1, "尺寸不得为 0，实际 {w}x{h}");
        let (w, h) = compute_size(10_000, 1, Some(1), Some(1));
        assert!(w >= 1 && h >= 1, "尺寸不得为 0，实际 {w}x{h}");
    }

    #[test]
    fn resize_rgba_returns_exact_requested_pixels() {
        let src = vec![0u8; 2 * 2 * 4];
        let out = resize_rgba(&src, 2, 2, 4, 6);
        assert_eq!(out.len(), 4 * 6 * 4);
        // 缩到 1x1 也不能少于 1 像素
        assert_eq!(resize_rgba(&src, 2, 2, 0, 0).len(), 1 * 1 * 4);
    }

    #[test]
    fn gif_colors_for_quality_is_descending() {
        assert_eq!(gif_colors_for_quality("lossless"), 256);
        assert_eq!(gif_colors_for_quality("high"), 192);
        assert_eq!(gif_colors_for_quality("balanced"), 128);
        assert_eq!(gif_colors_for_quality("compressed"), 64);
        assert_eq!(gif_colors_for_quality("未知"), 128);
    }

    #[test]
    fn format_mb_uses_one_decimal() {
        assert_eq!(format_mb(1024 * 1024), "1.0 MB");
        assert_eq!(format_mb(0), "0.0 MB");
        assert_eq!(format_mb(200 * 1024 * 1024), "200.0 MB");
    }

    #[test]
    fn strip_long_prefix_handles_unc_plain_and_normal() {
        assert_eq!(strip_long_prefix(r"\\?\UNC\server\share\a.png".to_string()), r"\\server\share\a.png");
        assert_eq!(strip_long_prefix(r"\\?\C:\dir\a.png".to_string()), r"C:\dir\a.png");
        assert_eq!(strip_long_prefix(r"C:\dir\a.png".to_string()), r"C:\dir\a.png");
        // 幂等：已去掉前缀的路径再调用一次不应被破坏
        let once = strip_long_prefix(r"\\?\C:\a.png".to_string());
        assert_eq!(strip_long_prefix(once.clone()), once);
    }

    #[test]
    fn atomic_write_creates_dirs_and_replaces_content() {
        let dir = tmp_dir("atomic");
        let out = dir.join("nested").join("a.bin");
        atomic_write(&out, b"first").expect("首次写入应成功");
        assert_eq!(std::fs::read(&out).unwrap(), b"first");
        atomic_write(&out, b"second-longer").expect("覆盖写入应成功");
        assert_eq!(std::fs::read(&out).unwrap(), b"second-longer");
        // 写完不应在同目录留下临时文件
        let leftovers: Vec<_> = std::fs::read_dir(dir.join("nested"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "不应残留临时文件：{leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_path_replaces_in_place_when_ext_matches_after_norm() {
        let reserved = Mutex::new(Vec::new());
        let opts = CompressOptions::default();
        // .jpeg 原文件 + .jpg 输出 → 必须原地替换，不能另存 photo.jpg 副本
        let p = output_path("C:\\dir\\photo.jpeg", &opts, "jpg", &reserved).unwrap();
        assert_eq!(p, PathBuf::from("C:\\dir\\photo.jpeg"));
        // 真正换格式时才改名
        let p = output_path("C:\\dir\\photo.png", &opts, "jpg", &reserved).unwrap();
        assert_eq!(p, PathBuf::from("C:\\dir\\photo.jpg"));
    }

    #[test]
    fn output_path_dedups_within_same_batch_in_output_dir() {
        let dir = tmp_dir("outdir");
        let dir_str = dir.to_string_lossy().to_string();
        let reserved = Mutex::new(Vec::new());
        let mut opts = CompressOptions::default();
        opts.output_dir = Some(dir_str.clone());
        // 不同目录的同名文件输出到同一目录：第二个必须自动改名，否则会覆盖前一个
        let a = output_path("C:\\a\\same.png", &opts, "jpg", &reserved).unwrap();
        let b = output_path("C:\\b\\same.png", &opts, "jpg", &reserved).unwrap();
        assert_ne!(a, b, "同批同名输出必须去重：{a:?} vs {b:?}");
        assert!(b.to_string_lossy().contains("same_1"), "第二个应带 _1 后缀：{b:?}");
        // 跨批次不残留：新建的空预约集合应重新从原名开始
        let fresh = Mutex::new(Vec::new());
        let c = output_path("C:\\c\\same.png", &opts, "jpg", &fresh).unwrap();
        assert_eq!(c.to_string_lossy(), format!("{}\\same.jpg", dir_str.trim_end_matches(['\\', '/'])).replace('/', "\\"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_paths_filters_extension_and_skips_backup_dir() {
        let dir = tmp_dir("expand");
        let png = sample_png(8, 8);
        std::fs::write(dir.join("a.png"), &png).unwrap();
        std::fs::write(dir.join("b.txt"), b"not an image").unwrap();
        std::fs::create_dir_all(dir.join("backup")).unwrap();
        std::fs::write(dir.join("backup").join("c.png"), &png).unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("d.jpg"), &png).unwrap();

        // 非递归：只收根目录的图片，跳过 backup 与非图片
        let got = expand_paths(vec![dir.to_string_lossy().to_string()], false).unwrap();
        assert_eq!(got.len(), 1, "非递归只应有 a.png：{got:?}");
        assert!(got[0].ends_with("a.png"));
        assert!(!got.iter().any(|p| p.contains("backup")), "不得扫描 backup 目录：{got:?}");

        // 递归：多收 sub/d.jpg，仍然跳过 backup
        let got = expand_paths(vec![dir.to_string_lossy().to_string()], true).unwrap();
        assert_eq!(got.len(), 2, "递归应有 a.png 与 d.jpg：{got:?}");
        assert!(!got.iter().any(|p| p.contains("backup")), "递归也不得进 backup：{got:?}");
        // 回传前端的路径必须是去前缀的（否则与「添加文件」路径不一致会被当成两条）
        assert!(!got.iter().any(|p| p.starts_with(r"\\?\")), "路径不得带长路径前缀：{got:?}");

        // 直接传文件：按扩展名过滤
        let got = expand_paths(vec![dir.join("b.txt").to_string_lossy().to_string()], false).unwrap();
        assert!(got.is_empty(), "非图片文件应被过滤：{got:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compress_one_never_enlarges_same_format_and_reports_done() {
        let dir = tmp_dir("compress");
        let src = dir.join("a.png");
        let png = sample_png(64, 64);
        std::fs::write(&src, &png).unwrap();
        let before = std::fs::metadata(&src).unwrap().len();

        let reserved = Mutex::new(Vec::new());
        let r = compress_one(src.to_str().unwrap(), &CompressOptions::default(), &reserved);
        assert_eq!(r.status, "done", "压缩应成功：{:?}", r.error);
        assert!(src.exists(), "原文件必须还在");
        let after = std::fs::metadata(&src).unwrap().len();
        assert!(after <= before, "同格式压缩不应变大：{before} -> {after}");
        assert_eq!(r.original_size, before);
        assert!(r.new_size.unwrap() <= before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compress_one_rejects_oversized_file_without_reading_it() {
        let dir = tmp_dir("oversize");
        let src = dir.join("huge.png");
        // 只造一个「声称超限」的稀疏文件：写入末尾 1 字节，不真的分配 201MB
        let target = MAX_INPUT_BYTES + 1;
        let f = std::fs::File::create(&src).unwrap();
        f.set_len(target).unwrap();
        drop(f);

        let reserved = Mutex::new(Vec::new());
        let r = compress_one(src.to_str().unwrap(), &CompressOptions::default(), &reserved);
        assert_eq!(r.status, "failed");
        let err = r.error.unwrap_or_default();
        assert!(err.contains("文件过大"), "超限应给出明确提示，实际：{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_brings_back_backup_content() {
        let dir = tmp_dir("restore");
        let target = dir.join("a.png");
        let backup = dir.join("backup").join("a_1.png");
        std::fs::create_dir_all(dir.join("backup")).unwrap();
        std::fs::write(&target, b"compressed").unwrap();
        std::fs::write(&backup, b"original").unwrap();

        let out = vec![restore_one(RestoreItem {
            path: target.to_string_lossy().to_string(),
            backup_path: backup.to_string_lossy().to_string(),
        })];
        assert_eq!(std::fs::read(&target).unwrap(), b"original");
        assert_eq!(out[0].size, 8, "还原后大小应为备份大小");
        assert!(out[0].error.is_none(), "成功项不应带 error：{:?}", out[0].error);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_reports_per_item_error_without_failing_batch() {
        let dir = tmp_dir("restore-partial");
        let target = dir.join("a.png");
        std::fs::write(&target, b"current").unwrap();
        // 备份文件名与该文件不匹配（stem 不符）：应被拒绝
        let bad_backup = dir.join("backup").join("other_1.png");
        std::fs::create_dir_all(dir.join("backup")).unwrap();
        std::fs::write(&bad_backup, b"x").unwrap();

        let out = vec![restore_one(RestoreItem {
            path: target.to_string_lossy().to_string(),
            backup_path: bad_backup.to_string_lossy().to_string(),
        })];
        assert!(out[0].error.is_some(), "非法备份应在该项报 error：{:?}", out[0]);
        assert_eq!(std::fs::read(&target).unwrap(), b"current", "原文件不应被改动");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn webp_icc_embedding_produces_valid_extended_container() {
        let rgba = image::RgbaImage::from_pixel(4, 3, image::Rgba([255, 0, 0, 255]));
        // 无 ICC 基线：simple 格式，首 chunk 不应是 VP8X
        let base = encode_webp(&rgba, 100, true, None).unwrap();
        assert!(&base[12..16] != b"VP8X", "无 ICC 时不应产生 VP8X");

        let fake_icc = b"FAKE-ICC-DATA".to_vec();
        let out = encode_webp(&rgba, 100, true, Some(&fake_icc)).unwrap();
        assert_eq!(&out[0..4], b"RIFF");
        assert_eq!(&out[8..12], b"WEBP");
        assert_eq!(&out[12..16], b"VP8X", "嵌入 ICC 后首个 chunk 应为 VP8X");
        assert_eq!(u32::from_le_bytes([out[16], out[17], out[18], out[19]]), 10);
        assert_eq!(out[20] & 0x20, 0x20, "VP8X 的 ICC 标志位应置位");
        // VP8X chunk（4+4+10=18 字节）后紧跟 ICCP，内容与传入一致
        let iccp_at = 12 + 18;
        assert_eq!(&out[iccp_at..iccp_at + 4], b"ICCP");
        let icc_size =
            u32::from_le_bytes([out[iccp_at + 4], out[iccp_at + 5], out[iccp_at + 6], out[iccp_at + 7]]) as usize;
        assert_eq!(icc_size, fake_icc.len());
        assert_eq!(&out[iccp_at + 8..iccp_at + 8 + icc_size], &fake_icc[..]);
        // RIFF 总大小字段与实际长度自洽
        assert_eq!(
            out.len(),
            8 + u32::from_le_bytes([out[4], out[5], out[6], out[7]]) as usize
        );
        // 通用解码端仍能读出图像（容器结构没被破坏）
        let img = image::load_from_memory(&out).expect("嵌入 ICC 后应仍可正常解码");
        assert_eq!((img.width(), img.height()), (4, 3));
    }
}
