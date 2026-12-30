import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { PhysicalSize } from "@tauri-apps/api/dpi";
import { open } from "@tauri-apps/plugin-dialog";
import { openUrl } from "@tauri-apps/plugin-opener";
import "./styles.css";

type Status = "pending" | "processing" | "done" | "failed";

interface FileItem {
  name: string;
  path: string;
  originalSize: number;
  newSize: number | null;
  savedPercent: number | null;
  status: Status;
  error?: string | null;
  backupPath?: string | null;
}

const files: FileItem[] = [];
const selected = new Set<string>();
/** 行 DOM 缓存：进度更新时只 patch 对应行，避免全量重建 */
const rowEls = new Map<string, HTMLElement>();
/** 「指定目录」模式选中的输出目录 */
let outputDir: string | null = null;

const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const listPanelEl = $<HTMLDivElement>("listPanel");
const listEl = $<HTMLDivElement>("file-list");
const emptyStateEl = $<HTMLDivElement>("emptyState");
const summaryEl = $<HTMLSpanElement>("summary");
const dropzoneEl = $<HTMLElement>("dropzone");
/** 压缩进度指示：全局「已处理 N / 共 M」计数器 + 细进度条 */
const progressWrapEl = $<HTMLElement>("progressWrap");
const progressTextEl = $<HTMLSpanElement>("progressText");
const progressBarEl = $<HTMLElement>("progressBar");
let progressTotal = 0;
let progressDone = 0;

/** 浏览器预览环境没有 Tauri 运行时：窗口控制/进度/拖拽等 Tauri API 仅真实 app 内启用 */
const hasTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

function fmtSize(bytes: number): string {
  // 负数（转格式后反而变大）要单独处理：否则 -1234567 < 1024 恒成立，
  // 会被当成字节显示成 "-1234567 B" 这种没有单位的长串
  if (bytes < 0) return `-${fmtSize(-bytes)}`;
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / 1024 / 1024).toFixed(2)} MB`;
}

function escapeHtml(s: string): string {
  const map: Record<string, string> = { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" };
  return s.replace(/[&<>"']/g, (c) => map[c]);
}

function statusBadge(status: Status): string {
  if (status === "done") {
    return `<span class="badge badge-success"><svg viewBox="0 0 24 24"><polyline points="20 6 9 17 4 12"/></svg>已完成</span>`;
  }
  if (status === "failed") {
    return `<span class="badge badge-danger"><svg viewBox="0 0 24 24"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>失败</span>`;
  }
  if (status === "processing") {
    return `<span class="badge badge-info"><svg class="spin" viewBox="0 0 24 24"><path d="M21 12a9 9 0 1 1-6.219-8.56"/></svg>处理中</span>`;
  }
  return `<span class="badge badge-muted"><svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="10"/><polyline points="12 6 12 12 16 14"/></svg>待处理</span>`;
}

/** 节省列 HTML：节省为绿、变大（格式转换）为红、无空间为灰「已最优」 */
function savedHtml(f: FileItem): string {
  if (f.savedPercent == null) return `<span class="saved-none">—</span>`;
  const p = f.savedPercent;
  // 达到 1% 才显示百分比：0.6% 四舍五入成 -1% 属于误导
  if (p >= 1) return `<span class="saved">-${p.toFixed(0)}%</span>`;
  if (p <= -1) return `<span class="saved-bad">+${Math.abs(p).toFixed(0)}%</span>`;
  return `<span class="saved-none">已最优</span>`;
}

function statusCellHtml(f: FileItem): string {
  return `<span class="status-cell">${statusBadge(f.status)}</span>`;
}

function rowHtml(f: FileItem): string {
  const newSize = f.newSize != null ? fmtSize(f.newSize) : "—";
  const sel = selected.has(f.path);
  const errAttr = f.error ? ` title="${escapeHtml(f.error)}"` : "";
  // 失败行：短文案 + 重试按钮（完整错误在行 title 提示里）；有备份则提示可还原
  const hint = f.status === "failed"
    ? `<span class="failure-note">失败 <button class="btn btn-ghost btn-mini" data-retry type="button">重试</button></span>`
    : f.backupPath
      ? "<span>已备份 · 点击选中可还原</span>"
      : "";
  return `
    <div class="list-row${sel ? " selected" : ""}" data-path="${escapeHtml(f.path)}"${errAttr}>
      <span><label class="check"><input type="checkbox"${sel ? " checked" : ""}><span class="box"></span></label></span>
      <div class="file-name">
        <span class="f-ic"><svg viewBox="0 0 24 24"><rect x="3" y="3" width="18" height="18" rx="2"/><circle cx="8.5" cy="8.5" r="1.5"/><path d="M21 15l-5-5L5 21"/></svg></span>
        <div class="f-txt"><b>${escapeHtml(f.name)}</b>${hint}</div>
      </div>
      <span class="size-from num">${fmtSize(f.originalSize)}</span>
      <span class="size-to num">${newSize}</span>
      ${savedHtml(f)}
      ${statusCellHtml(f)}
    </div>`;
}

/** 只 patch 某一行（压缩进度时调用，避免全量重建 DOM） */
function updateRow(f: FileItem): void {
  const row = rowEls.get(f.path);
  if (!row) return;
  const sizeFrom = row.querySelector(".size-from");
  const sizeTo = row.querySelector(".size-to");
  const savedEl = row.querySelector(".saved, .saved-none, .saved-bad");
  const statusCell = row.querySelector(".status-cell");
  if (sizeFrom) sizeFrom.textContent = fmtSize(f.originalSize);
  if (sizeTo) sizeTo.textContent = f.newSize != null ? fmtSize(f.newSize) : "—";
  if (savedEl) {
    const tmp = document.createElement("div");
    tmp.innerHTML = savedHtml(f);
    savedEl.replaceWith(tmp.firstElementChild!);
  }
  if (statusCell) {
    const tmp = document.createElement("div");
    tmp.innerHTML = statusCellHtml(f);
    statusCell.replaceWith(tmp.firstElementChild!);
  }
  // 备份提示 / 失败重试按钮 / 错误提示 / 选中态（含复选框）
  const fTxt = row.querySelector<HTMLElement>(".f-txt");
  if (fTxt) {
    const b = fTxt.querySelector("b");
    fTxt.innerHTML = "";
    if (b) fTxt.appendChild(b);
    if (f.status === "failed") {
      fTxt.insertAdjacentHTML(
        "beforeend",
        `<span class="failure-note">失败 <button class="btn btn-ghost btn-mini" data-retry type="button">重试</button></span>`,
      );
    } else if (f.backupPath) {
      fTxt.insertAdjacentHTML("beforeend", "<span>已备份 · 点击选中可还原</span>");
    }
  }
  const cb = row.querySelector<HTMLInputElement>(".check input");
  if (cb) cb.checked = selected.has(f.path);
  row.title = f.error || "";
  row.classList.toggle("selected", selected.has(f.path));
}

/** 节省总量：已完成条目的「原大小 − 新大小」之和（updateSummary 与压缩完成提示共用） */
function savedTotal(items: FileItem[]): number {
  return items.reduce((s, f) => s + (f.newSize != null ? f.originalSize - f.newSize : 0), 0);
}

function updateSummary(): void {
  if (files.length === 0) {
    summaryEl.textContent = "0 个文件";
    requestFitWindow();
    return;
  }
  const doneCount = files.filter((f) => f.status === "done").length;
  const saved = savedTotal(files);
  summaryEl.textContent = doneCount > 0 ? `${files.length} 个文件 · 已省 ${fmtSize(saved)}` : `${files.length} 个文件`;
}

/** 全局压缩进度指示：基于事件里的「已处理数 / 总数」更新计数器与细进度条 */
function updateProgress(): void {
  if (progressTotal <= 0) {
    progressWrapEl.classList.add("hidden");
    return;
  }
  progressWrapEl.classList.remove("hidden");
  progressTextEl.textContent = `已处理 ${progressDone} / ${progressTotal}`;
  const pct = Math.min(100, Math.round((progressDone / progressTotal) * 100));
  progressBarEl.style.width = `${pct}%`;
}

function render(): void {
  const has = files.length > 0;
  listPanelEl.classList.toggle("hidden", !has);
  emptyStateEl.classList.toggle("show", !has);
  if (!has) {
    listEl.innerHTML = "";
    rowEls.clear();
    summaryEl.textContent = "0 个文件";
    requestFitWindow();
    return;
  }
  listEl.innerHTML = files.map(rowHtml).join("");
  rowEls.clear();
  listEl.querySelectorAll<HTMLElement>(".list-row").forEach((r) => {
    const p = r.dataset.path;
    if (p) rowEls.set(p, r);
  });
  updateSummary();
  syncSelectAll();
  requestFitWindow();
}

function getRecursiveValue(): boolean {
  const tab = document.querySelector<HTMLElement>(".tab.active")?.getAttribute("data-tab") || "t1";
  // 三个页签各有自己的「包含子文件夹」开关（t3 此前缺开关，只能读到 t1 的隐藏状态）
  const id = tab === "t2" ? "t2-recursive" : tab === "t3" ? "t3-recursive" : "t1-recursive";
  return ($(id) as HTMLInputElement).checked;
}

async function addPaths(paths: string[]): Promise<void> {
  // 压缩进行中不收新文件：expand_paths 是异步的，返回时压缩已完成并整批回写，
  // 新增文件会被静默抹掉（拖拽入口已有同款守卫，这里兜住文件/文件夹按钮等所有入口）
  if (compressing) {
    showMsg("info", "正在压缩中，请稍后再添加文件");
    return;
  }
  // 交给后端展开：目录按当前递归开关枚举，文件按扩展名过滤
  let expanded: string[];
  try {
    expanded = await invoke<string[]>("expand_paths", { paths, recursive: getRecursiveValue() });
  } catch (e) {
    console.error(e);
    // 只写控制台等于什么都没发生：拖完文件列表毫无变化，用户不知道是路径无效还是不支持
    showMsg("error", "添加失败：" + String(e));
    return;
  }
  // 拖入非图片文件 / 空目录时后端返回空数组：必须给出提示，否则用户不知道为什么什么都没发生
  if (expanded.length === 0) {
    showMsg("info", "未找到可用图片（支持 JPG · PNG · GIF · WebP · BMP · ICO）");
    return;
  }
  // 去重用 Set：原来用 files.some 线性查找，大列表是 O(n²)，几百个文件时明显卡顿
  const known = new Set(files.map((f) => f.path));
  for (const p of expanded) {
    if (known.has(p)) continue;
    known.add(p);
    const name = p.split(/[\\/]/).pop() || p;
    files.push({ name, path: p, originalSize: 0, newSize: null, savedPercent: null, status: "pending" });
  }
  render();
}

async function onAddFiles(): Promise<void> {
  try {
    const picked = await open({
      multiple: true,
      directory: false,
      filters: [{ name: "图片", extensions: ["jpg", "jpeg", "png", "gif", "webp", "bmp", "ico"] }],
    });
    if (!picked) return;
    await addPaths(Array.isArray(picked) ? picked : [picked]);
  } catch (e) {
    console.error(e);
  }
}

async function onAddFolder(): Promise<void> {
  try {
    const picked = await open({ directory: true });
    if (!picked) return;
    await addPaths(Array.isArray(picked) ? picked : [picked]);
  } catch (e) {
    console.error(e);
  }
}

function numOrNull(v: string): number | null {
  const n = parseInt(v, 10);
  if (!Number.isFinite(n) || n <= 0) return null;
  // 后端对应字段是 Option<u32>：填超过 4294967295 会让整批参数反序列化失败，
  // 弹出一长串 serde 内部报错还把所有文件标红。这里先按 u32 上限夹住
  return Math.min(n, 4294967295);
}

function collectOptions(): Record<string, unknown> {
  const tab = document.querySelector<HTMLElement>(".tab.active")?.getAttribute("data-tab") || "t1";
  if (tab === "t1") {
    return {
      mode: "default",
      backup: ($("t1-backup") as HTMLInputElement).checked,
      recursive: ($("t1-recursive") as HTMLInputElement).checked,
    };
  }
  if (tab === "t2") {
    const inplace = ($("t2-mode-inplace") as HTMLInputElement).checked;
    return {
      mode: "custom",
      format: ($("t2-format") as HTMLSelectElement).value,
      maxWidth: numOrNull(($("t2-maxw") as HTMLInputElement).value),
      maxHeight: numOrNull(($("t2-maxh") as HTMLInputElement).value),
      quality: ($("t2-quality") as HTMLSelectElement).value,
      backup: ($("t2-backup") as HTMLInputElement).checked,
      recursive: ($("t2-recursive") as HTMLInputElement).checked,
      outputDir: inplace ? null : outputDir,
    };
  }
  const size = parseFloat(($("t3-size") as HTMLInputElement).value) || 0;
  const unit = ($("t3-unit") as HTMLSelectElement).value;
  const bytes = unit === "MB" ? size * 1024 * 1024 : size * 1024;
  const qualityFirst = ($("t3-strat-quality") as HTMLInputElement).checked;
  return {
    mode: "target",
    // 保持原格式：此前硬编码 jpeg，会把 PNG/WebP 强制转 JPEG——丢透明通道，
    // 还会在原目录多出一个 .jpg 文件（原图仍在），用户以为"压缩"却得到两个文件
    format: "keep",
    targetBytes: Math.round(bytes),
    strategy: qualityFirst ? "quality_first" : "size_first",
    backup: true,
  };
}

/** 压缩进行中标志：防止重复点击「开始压缩」并发写同一批文件 */
let compressing = false;
/** 还原进行中标志：与压缩互斥 —— 还原覆盖原文件的同时压缩并发读同一文件，
 *  会读到撕裂内容产生损坏产物，且晚到的还原结果会用陈旧大小覆盖压缩结果 */
let restoring = false;
/** 上一轮压缩参数：失败行「重试」时对该文件复用 */
let lastCompressOptions: Record<string, unknown> | null = null;
/** 重试中的文件路径：期间忽略进度事件（单文件重试的 index 与列表行错位） */
let retryingPath: string | null = null;

/** 压缩期间切换这批按钮的可用态：防止压缩中清空/新增/还原导致结果错乱 */
function setBusyButtons(disabled: boolean): void {
  for (const id of ["btn-clear", "btn-add-files", "btn-add-folder", "btn-restore-selected", "btn-restore-all"]) {
    ($(id) as HTMLButtonElement).disabled = disabled;
  }
}

async function onCompress(): Promise<void> {
  if (files.length === 0 || compressing || restoring) return;
  const options = collectOptions();
  // 「压缩至指定大小」必须填写目标大小
  const targetBytes = options.targetBytes as number | undefined;
  if (options.mode === "target" && !(typeof targetBytes === "number" && targetBytes > 0)) {
    showMsg("error", "请输入目标大小");
    return;
  }
  // 「指定目录」必须真的选过目录：outputDir 为 null 时后端会按「原地覆盖」处理，
  // 会悄无声息地覆写用户原图
  if (
    options.mode === "custom" &&
    !($("t2-mode-inplace") as HTMLInputElement).checked &&
    outputDir === null
  ) {
    showMsg("error", "请先点击「选择…」指定输出目录");
    return;
  }
  compressing = true;
  lastCompressOptions = options;
  const btnCompress = $<HTMLButtonElement>("btn-compress");
  btnCompress.disabled = true;
  setBusyButtons(true);
  const paths = files.map((f) => f.path);
  // 重新压缩：除了状态，还要清掉上一轮的结果，否则失败/旧大小会残留显示成脏数据。
  // backupPath 不清：重跑命中「没更小就保留原文件」时不再产生新备份，
  // 但 backup/ 里那份旧备份仍然有效，清掉会让「还原」失去入口
  files.forEach((f) => {
    f.status = "pending";
    f.newSize = null;
    f.savedPercent = null;
    f.error = null;
  });
  progressTotal = 0;
  progressDone = 0;
  updateProgress();
  render();
  try {
    const results = await invoke<FileItem[]>("compress_files", { paths, options });
    // 按路径就地合并结果，而不是整批覆盖：expand_paths 在途时用户仍可能点了压缩，
    // 整批 files.length=0 再 push 会把压缩开始后才加入的文件静默清空
    const byPath = new Map(results.map((r) => [r.path, r]));
    for (const f of files) {
      const r = byPath.get(f.path);
      if (r) {
        // backupPath 仅在本次真产生备份时覆盖：没写盘的结果（保留原文件）backupPath
        // 为 null，直接 Object.assign 会把上一轮的有效备份抹掉
        const { backupPath, ...rest } = r;
        Object.assign(f, rest);
        if (backupPath) f.backupPath = backupPath;
      }
    }
    // 进度事件已逐行实时 patch；完成后统一重渲染一次，确保最终结果列表与状态一致
    render();
    updateSummary();
    const saved = savedTotal(results);
    // 部分失败不能只报成功：失败信息藏在每一行的徽章里，顶部却是绿色"压缩完成"
    const failed = results.filter((f) => f.error).length;
    if (failed > 0) {
      showMsg("error", `完成 ${results.length - failed} 个，失败 ${failed} 个（详情见列表中失败行的提示）`);
    } else if (saved > 0) {
      showMsg("success", `压缩完成，已节省 ${fmtSize(saved)}`);
    } else if (saved < 0) {
      // 负节省 = 转格式后变大，后端已按「保留原文件」兜底，如实说明
      showMsg("info", "压缩完成：转格式后体积反而变大，已保留原文件");
    } else {
      // 全部已最优时毫无反馈，用户不知道这次点击有没有生效
      showMsg("info", "压缩完成，所选图片已是最佳大小");
    }
  } catch (e) {
    const inBatch = new Set(paths);
    files.forEach((f) => {
      // 只标记本次批次内的文件：expand_paths 在途新增的文件还没开始压缩，
      // 整批 Err（如参数反序列化失败）不该把它们标红
      if (!inBatch.has(f.path)) return;
      f.status = "failed";
      f.error = String(e);
    });
    render();
    showMsg("error", String(e));
  } finally {
    compressing = false;
    btnCompress.disabled = false;
    setBusyButtons(false);
    progressWrapEl.classList.add("hidden");
  }
}

async function restore(items: { path: string; backupPath: string }[]): Promise<void> {
  if (items.length === 0) return;
  // 与压缩互斥：还原覆盖原文件期间允许压缩会并发读写同一文件
  if (compressing || restoring) {
    showMsg("info", "正在压缩/还原中，请稍后再试");
    return;
  }
  restoring = true;
  const btnCompress = $<HTMLButtonElement>("btn-compress");
  btnCompress.disabled = true;
  setBusyButtons(true);
  // 后端逐项独立还原：每项结果带 error（成功项有落盘真实大小），
  // 单项失败不再让整批 Err、已成功的条目照常刷新
  try {
    const restored = await invoke<{ path: string; size: number; error?: string }[]>("restore_files", { items });
    const failedNames: string[] = [];
    for (const r of restored) {
      const f = files.find((x) => x.path === r.path);
      if (!f) continue;
      if (r.error) {
        f.status = "failed";
        f.error = "还原失败：" + r.error;
        failedNames.push(f.name);
        continue;
      }
      f.newSize = r.size;
      f.savedPercent = f.originalSize > 0 ? ((f.originalSize - r.size) / f.originalSize) * 100 : 0;
      f.status = "done";
      f.error = null;
    }
    if (failedNames.length > 0) {
      showMsg("error", `还原完成 ${restored.length - failedNames.length} 个，失败 ${failedNames.length} 个（详情见列表中失败行的提示）`);
    } else {
      showMsg("success", `已恢复 ${restored.length} 个文件`);
      // 仅全部成功时清空选中；失败项保留勾选，便于用户修正后再次还原
      selected.clear();
    }
  } catch (e) {
    // 整批调用本身失败（如序列化异常）：保留选中，用户可直接重试
    showMsg("error", "恢复失败：" + String(e));
  } finally {
    restoring = false;
    btnCompress.disabled = false;
    setBusyButtons(false);
  }
  render();
}

function onRestoreSelected(): void {
  const items = files
    .filter((f) => selected.has(f.path) && f.backupPath)
    .map((f) => ({ path: f.path, backupPath: f.backupPath! }));
  // 没有备份时静默什么都不做，用户会以为还原成功了。必须说明为什么没有备份
  if (items.length === 0) {
    showMsg("info", "选中的文件没有可还原的备份（「压缩到指定目录」不备份原图；命中「没更小就保留原文件」时原文件未改动，也不产生备份）");
    return;
  }
  void restore(items);
}

function onRestoreAll(): void {
  const items = files
    .filter((f) => f.backupPath)
    .map((f) => ({ path: f.path, backupPath: f.backupPath! }));
  if (items.length === 0) {
    showMsg("info", "没有可还原的备份（「压缩到指定目录」不备份原图；命中「没更小就保留原文件」时原文件未改动，也不产生备份）");
    return;
  }
  void restore(items);
}

/* ===== 失败行重试：复用上一轮压缩参数，仅对该文件重跑 ===== */
async function retryOne(path: string): Promise<void> {
  // 忙时有反馈：此前静默 return，用户点「重试」毫无反应会以为按钮坏了
  if (compressing || restoring || retryingPath) {
    showMsg("info", "正在压缩/还原中，请稍后再试");
    return;
  }
  const f = files.find((x) => x.path === path);
  if (!f || f.status !== "failed" || !lastCompressOptions) return;
  compressing = true;
  retryingPath = path;
  setBusyButtons(true);
  // 重试期间同样禁用「开始压缩」：否则按钮可点但因 compressing 守卫静默无反应
  $<HTMLButtonElement>("btn-compress").disabled = true;
  f.status = "processing";
  f.error = null;
  updateRow(f);
  try {
    const results = await invoke<FileItem[]>("compress_files", { paths: [path], options: lastCompressOptions });
    if (results[0]) {
      // backupPath 仅在真产生备份时覆盖（同 onCompress）
      const { backupPath, ...rest } = results[0];
      Object.assign(f, rest);
      if (backupPath) f.backupPath = backupPath;
    } else {
      f.status = "failed";
      f.error = "重试失败";
    }
  } catch (e) {
    f.status = "failed";
    f.error = String(e);
    showMsg("error", String(e));
  } finally {
    compressing = false;
    setBusyButtons(false);
    $<HTMLButtonElement>("btn-compress").disabled = false;
    updateRow(f);
    updateSummary();
    // 延迟清空守卫标志：await invoke 的返回值与后端 app.emit 的进度事件走不同投递
    // 通道，返回先到而事件仍在途的情况确实存在。立刻清空会让迟到的事件穿过守卫
    // —— 它的 index 相对重试批次恒为 0，于是把重试结果错写进列表第一行。
    setTimeout(() => {
      retryingPath = null;
    }, 200);
  }
}

/* ===== 主题 ===== */
function applyTheme(dark: boolean): void {
  document.documentElement.setAttribute("data-theme", dark ? "dark" : "light");
  // 图标表示当前模式：亮界面显示太阳、暗界面显示月亮
  $("winMoon").classList.toggle("hidden", !dark);
  $("winSun").classList.toggle("hidden", dark);
  localStorage.setItem("theme", dark ? "dark" : "light");
  // 窗口背景色跟随主题：窗口 resize 时新露出的区域不闪黑/白。
  // ① WebView 自身的默认背景（setBackgroundColor，需 8 位不透明 hex #RRGGBBAA）；
  // ② 窗口类背景刷（set_window_bg）——无边框窗口变高时新露出的客户区由它填充，
  //    tao 默认为空刷子，系统不擦除 → DWM 合成出黑色，这才是「闪黑」的来源。
  // 两者都设为页面底色（styles.css 的 --bg-2），resize 时看不到色差。
  if (hasTauri) {
    // 底色取自 styles.css 的 --bg-2（单一数据源）：此前硬编码 "#232324"/"#F7F8FA"，
    // 与 CSS 变量各存一份，改主题色时极易漏改
    const bg = getComputedStyle(document.documentElement).getPropertyValue("--bg-2").trim();
    getCurrentWindow()
      .setBackgroundColor(`${bg}FF`)
      .catch(() => {
        /* 低版本 Tauri 无此 API 时忽略 */
      });
    invoke("set_window_bg", { color: bg }).catch(() => {
      /* 非 Windows / 旧版本忽略 */
    });
  }
}

function initTheme(): void {
  const saved = localStorage.getItem("theme");
  const dark = saved ? saved === "dark" : window.matchMedia("(prefers-color-scheme: dark)").matches;
  applyTheme(dark);
  $("btn-theme").addEventListener("click", () => {
    applyTheme(document.documentElement.getAttribute("data-theme") !== "dark");
  });
}

/* ===== 标签页 ===== */
function switchTab(t: HTMLElement): void {
  const tabs = Array.from(document.querySelectorAll<HTMLElement>(".tab"));
  tabs.forEach((x) => {
    const on = x === t;
    x.classList.toggle("active", on);
    x.setAttribute("aria-selected", String(on));
  });
  document.querySelectorAll(".tab-pane").forEach((x) => x.classList.remove("active"));
  document.getElementById(t.getAttribute("data-tab")!)!.classList.add("active");
  // 切到「自定义压缩」时同步一次输出目录显隐（radio 状态持久，防御显示与状态脱节）
  if (t.getAttribute("data-tab") === "t2") syncOutputDir();
  void fitWindow();
}

function initTabs(): void {
  const tabs = Array.from(document.querySelectorAll<HTMLElement>(".tab"));
  tabs.forEach((t) => {
    t.addEventListener("click", () => switchTab(t));
    // 页签键盘可达：← → 在三个页签间移动（role=tab 已声明，配合 tabindex 可聚焦）
    t.addEventListener("keydown", (e) => {
      if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
      e.preventDefault();
      const i = tabs.indexOf(t);
      const next = tabs[(i + (e.key === "ArrowRight" ? 1 : tabs.length - 1)) % tabs.length];
      next.focus();
      switchTab(next);
    });
  });
}

/** 「指定目录」输出：切换显隐 + 目录选择 */
function syncOutputDir(): void {
  const dirField = $("t2DirField");
  // 与 radio 当前状态强制同步（切 tab 时 radio 状态持久，若上次选过「指定目录」，
  // 切回本 tab 时输出目录保持显示——与 demo 行为一致；此处确保状态从不脱节）
  const next = ($("t2-mode-dir") as HTMLInputElement).checked ? "" : "none";
  if (dirField.style.display !== next) {
    dirField.style.display = next;
  }
}

function initOutputDir(): void {
  syncOutputDir(); // 启动时同步一次（防御初始状态不一致）
  const sync = syncOutputDir;
  $("t2-mode-inplace").addEventListener("change", sync);
  $("t2-mode-dir").addEventListener("change", sync);
  $("btn-pick-dir").addEventListener("click", async () => {
    try {
      const dir = await open({ directory: true });
      if (dir) {
        outputDir = Array.isArray(dir) ? dir[0] : dir;
        ($("t2-outdir") as HTMLInputElement).value = outputDir ?? "";
      }
    } catch (e) {
      console.error(e);
    }
  });
}

/* ===== 行选择（行点击 / 复选框联动） ===== */
function toggleSelect(path: string, row: HTMLElement, checked?: boolean): void {
  const want = checked ?? !selected.has(path);
  if (want) selected.add(path);
  else selected.delete(path);
  const cb = row.querySelector<HTMLInputElement>(".check input");
  if (cb) cb.checked = want;
  row.classList.toggle("selected", want);
  const f = files.find((x) => x.path === path);
  if (f) updateRow(f);
  syncSelectAll();
}

function initSelection(): void {
  listEl.addEventListener("click", (e) => {
    const target = e.target as HTMLElement;
    const row = target.closest<HTMLElement>(".list-row");
    const path = row?.dataset.path;
    if (!row || !path) return;
    // 失败行的「重试」按钮：阻断行选中逻辑，仅重试该文件
    if (target.closest("[data-retry]")) {
      void retryOne(path);
      return;
    }
    if (target.closest(".check")) {
      // 点复选框：浏览器已切换 input 状态，按实际状态同步
      const cb = row.querySelector<HTMLInputElement>(".check input");
      if (cb) toggleSelect(path, row, cb.checked);
      return;
    }
    toggleSelect(path, row);
  });
  // 键盘可达：行内复选框可 Tab 聚焦 + 空格切换，但 click 事件不触发
  // （此前只有 click 监听，键盘操作会让 selected 集合与界面脱节）
  listEl.addEventListener("change", (e) => {
    const cb = e.target as HTMLInputElement;
    if (!(cb instanceof HTMLInputElement) || cb.type !== "checkbox") return;
    const row = cb.closest<HTMLElement>(".list-row");
    const path = row?.dataset.path;
    if (row && path) toggleSelect(path, row, cb.checked);
  });
}

/* ===== 列表头全选（含 indeterminate 半选态） ===== */
function syncSelectAll(): void {
  const all = $("picSelectAll") as HTMLInputElement | null;
  if (!all) return;
  const checked = files.filter((f) => selected.has(f.path)).length;
  all.checked = checked > 0 && checked === files.length;
  all.indeterminate = checked > 0 && checked < files.length;
}

function initSelectAll(): void {
  const all = $("picSelectAll") as HTMLInputElement | null;
  if (!all) return;
  all.addEventListener("change", () => {
    if (all.checked) files.forEach((f) => selected.add(f.path));
    else selected.clear();
    // 只同步各行的复选框与选中态：全量 render 会重建整个列表（几百张图时明显卡顿，且滚动位置归零）
    for (const f of files) {
      const row = rowEls.get(f.path);
      if (!row) continue;
      const cb = row.querySelector<HTMLInputElement>(".check input");
      if (cb) cb.checked = selected.has(f.path);
      row.classList.toggle("selected", selected.has(f.path));
    }
    syncSelectAll();
  });
}

/* ===== 开源项目清单（致谢） ===== */
interface LicenseItem { n: string; a: string; l: string; u: string; }
interface LicenseText { id: string; title: string; text: string; }

// 与后端 get_licenses 同源，供浏览器演示模式展示
const DEMO_LICENSES: LicenseItem[] = [
  { n: "Tauri", a: "Tauri Contributors", l: "Apache-2.0 OR MIT", u: "https://github.com/tauri-apps/tauri" },
  { n: "tauri-plugin-dialog", a: "Tauri Contributors", l: "Apache-2.0 OR MIT", u: "https://github.com/tauri-apps/plugins-workspace" },
  { n: "tauri-plugin-opener", a: "Tauri Contributors", l: "Apache-2.0 OR MIT", u: "https://github.com/tauri-apps/plugins-workspace" },
  { n: "serde", a: "David Tolnay", l: "MIT OR Apache-2.0", u: "https://github.com/serde-rs/serde" },
  { n: "serde_json", a: "David Tolnay", l: "MIT OR Apache-2.0", u: "https://github.com/serde-rs/json" },
  { n: "indexmap", a: "indexmap contributors", l: "Apache-2.0 OR MIT", u: "https://github.com/indexmap-rs/indexmap" },
  { n: "image", a: "The image-rs Developers", l: "MIT OR Apache-2.0", u: "https://github.com/image-rs/image" },
  { n: "oxipng", a: "Joshua Holmer", l: "MIT", u: "https://github.com/shssoichiro/oxipng" },
  { n: "mozjpeg", a: "Kornel", l: "IJG", u: "https://github.com/ImageOptim/mozjpeg-rust" },
  { n: "mozjpeg-sys", a: "Kornel", l: "IJG AND Zlib AND BSD-3-Clause", u: "https://github.com/kornelski/mozjpeg-sys" },
  { n: "webp", a: "Jared Forth", l: "MIT OR Apache-2.0", u: "https://github.com/jaredforth/webp" },
  { n: "libwebp-sys", a: "XianYou, Kornel Lesiński", l: "MIT AND BSD-3-Clause", u: "https://github.com/NoXF/libwebp-sys" },
  { n: "gif", a: "The image-rs Developers", l: "MIT OR Apache-2.0", u: "https://github.com/image-rs/image-gif" },
  { n: "color_quant", a: "nwin", l: "MIT", u: "https://github.com/image-rs/color_quant" },
  { n: "@tauri-apps/api", a: "Tauri Contributors", l: "Apache-2.0 OR MIT", u: "https://github.com/tauri-apps/tauri" },
  { n: "@tauri-apps/plugin-dialog", a: "Tauri Contributors", l: "Apache-2.0 OR MIT", u: "https://github.com/tauri-apps/plugins-workspace" },
  { n: "@tauri-apps/plugin-opener", a: "Tauri Contributors", l: "Apache-2.0 OR MIT", u: "https://github.com/tauri-apps/plugins-workspace" },
  { n: "Inter", a: "The Inter Project Authors", l: "OFL-1.1", u: "https://github.com/rsms/inter" },
  { n: "Source Han Sans", a: "Adobe", l: "OFL-1.1", u: "https://github.com/adobe-fonts/source-han-sans" },
];

/* ===== 版权弹窗 ===== */
async function initAbout(): Promise<void> {
  // 弹窗 logo 复用标题栏 logo（避免两处内嵌 300 行重复 SVG + 重复渐变 id）
  const titleLogo = document.querySelector<HTMLElement>(".titlebar .logo");
  if (titleLogo) $("about-logo").innerHTML = titleLogo.innerHTML;
  // 软件信息仅展示 名称/版本/版权 三行（版本/版权来自 tauri.conf.json 单一数据源）
  try {
    const info = await invoke<Record<string, string>>("get_app_info");
    const shownKeys = new Set(["名称", "版本", "版权"]);
    $("about-body").innerHTML = Object.entries(info)
      .filter(([k]) => shownKeys.has(k))
      .map(([k, v]) => `<div class="about-row"><span class="k">${escapeHtml(k)}</span><span>${escapeHtml(v)}</span></div>`)
      .join("");
  } catch (e) {
    console.error(e);
  }
  // 开源项目致谢：真机从后端 get_licenses 拉取并动态渲染；浏览器演示模式用 DEMO_LICENSES
  const licUl = $("licList");
  const fillLicenses = (items: LicenseItem[]): void => {
    if (!licUl) return;
    licUl.innerHTML = "";
    items.forEach((t) => {
      const li = document.createElement("li");
      li.innerHTML =
        `<span class="li-main"><a class="lic-link" href="${escapeHtml(t.u)}" target="_blank" rel="noopener" title="在 GitHub 打开">${escapeHtml(t.n)}</a>` +
        `<i>${escapeHtml(t.a)}</i></span><span class="lic">${escapeHtml(t.l)}</span>`;
      licUl.appendChild(li);
    });
  };
  if (hasTauri) {
    invoke<LicenseItem[]>("get_licenses").then(fillLicenses).catch((e) => console.error("读取开源清单失败:", e));
  } else {
    fillLicenses(DEMO_LICENSES);
  }

  // 许可证全文：编译期嵌入 exe，离线可读；浏览器演示模式无此数据，隐藏该区块
  const fillLicenseTexts = (items: LicenseText[]): void => {
    const box = $("licTexts");
    box.innerHTML = "";
    items.forEach((t) => {
      const d = document.createElement("details");
      const sum = document.createElement("summary");
      sum.textContent = `${t.id} · ${t.title}`;
      const pre = document.createElement("pre");
      pre.textContent = t.text;
      d.append(sum, pre);
      box.appendChild(d);
    });
  };
  if (hasTauri) {
    invoke<LicenseText[]>("get_license_texts").then(fillLicenseTexts).catch((e) => console.error("读取许可证全文失败:", e));
  } else {
    $("licTexts").closest(".about-license-texts")?.setAttribute("hidden", "");
  }

  const aboutModal = $("aboutModal");
  // 键盘处理：ESC 关闭 + Tab 焦点陷阱（在对话框内首个/末个可聚焦元素间循环）
  const onAboutKey = (e: KeyboardEvent) => {
    if (e.key === "Escape") {
      e.preventDefault();
      closeAbout();
      return;
    }
    if (e.key !== "Tab") return;
    const focusables = aboutModal.querySelectorAll<HTMLElement>(
      "button, a[href], input, [tabindex]:not([tabindex='-1'])",
    );
    if (focusables.length === 0) return;
    const first = focusables[0];
    const last = focusables[focusables.length - 1];
    if (e.shiftKey && document.activeElement === first) {
      e.preventDefault();
      last.focus();
    } else if (!e.shiftKey && document.activeElement === last) {
      e.preventDefault();
      first.focus();
    }
  };
  const openAbout = () => {
    aboutModal.classList.add("show");
    // 记录触发按钮，关闭后焦点归还；打开时焦点移入对话框首个可聚焦元素
    aboutModal.dataset.trigger = (document.activeElement as HTMLElement | null)?.id || "";
    document.addEventListener("keydown", onAboutKey);
    const focusables = aboutModal.querySelectorAll<HTMLElement>(
      "button, a[href], input, [tabindex]:not([tabindex='-1'])",
    );
    focusables[0]?.focus();
  };
  const closeAbout = () => {
    aboutModal.classList.remove("show");
    document.removeEventListener("keydown", onAboutKey);
    const t = aboutModal.dataset.trigger;
    if (t) $(t)?.focus();
  };
  $("btn-about").addEventListener("click", openAbout);
  $("btn-close-about").addEventListener("click", closeAbout);
  $("btn-close-about-ok").addEventListener("click", closeAbout);
  $("about-mask").addEventListener("click", closeAbout);
  // 开源项目链接：全部经 opener 插件在系统默认浏览器打开（WebView 内 target=_blank 会被拦截）
  $("aboutModal").addEventListener("click", (e) => {
    const link = (e.target as HTMLElement).closest<HTMLAnchorElement>("a.lic-link");
    if (!link) return;
    e.preventDefault();
    const url = link.getAttribute("href");
    if (url) openUrl(url).catch((err) => console.error("打开链接失败:", err));
  });
  // 软件官网：a 标签在 WebView 内 target=_blank 会被拦截，preventDefault 后走 opener 插件
  const siteLink = $("btn-about-site") as HTMLAnchorElement;
  siteLink.addEventListener("click", (e) => {
    e.preventDefault();
    const href = siteLink.getAttribute("href");
    if (href) openUrl(href).catch((err) => console.error("打开官网失败:", err));
  });
}

/* ===== 压缩进度事件 ===== */
async function initProgress(): Promise<void> {
  await listen<{ index: number; total: number; name?: string; status?: string; result?: FileItem }>(
    "compress-progress",
    (event) => {
      // 批次已收尾（finally 已隐藏进度条）后到达的迟到事件直接丢弃：
      // 否则会把进度条重新点亮并永久停留；重试批次同理（index 会错行）
      if (!compressing || retryingPath) return;
      const { index, total, status, result } = event.payload;
      const f = files[index];
      if (!f) return;
      if (typeof total === "number" && total > 0) progressTotal = total;
      if (result) {
        // 压缩完成一个：立即更新该文件的完整信息（原大小/新大小/节省/状态）
        Object.assign(f, result);
        progressDone += 1;
      } else if (status) {
        // 处理中：仅更新状态
        f.status = status as Status;
      }
      updateRow(f);
      updateProgress();
    },
  );
}

/* ===== 拖拽添加 ===== */
async function initDragDrop(): Promise<void> {
  await getCurrentWebview().onDragDropEvent((event) => {
    const t = event.payload.type;
    if (t === "over") dropzoneEl.classList.add("drag-over");
    else if (t === "leave") dropzoneEl.classList.remove("drag-over");
    else if (t === "drop") {
      dropzoneEl.classList.remove("drag-over");
      // 压缩/重试进行中忽略拖入：此时回调会 files.length=0 再整批 push 结果，
      // 新拖入的文件会被静默抹掉（未压缩、无任何提示）
      if (compressing || retryingPath) {
        showMsg("info", "正在压缩中，请稍后再添加文件");
        return;
      }
      void addPaths(event.payload.paths);
    }
  });
}

/* ===== 窗口高度随内容自适应（防抖 120ms） =====
   窗口宽度严格固定 960；高度取内容自然高度，下限 560、上限屏幕可用高。
   内容超高时窗口停在屏幕高，由 .main 内部滚动——不再让窗口无节制长高。 */
let fitPending = false;
const WIN_MIN_HEIGHT = 560;

function requestFitWindow(): void {
  if (!hasTauri || fitPending) return;
  fitPending = true;
  setTimeout(() => {
    fitPending = false;
    void fitWindow();
  }, 120);
}

async function fitWindow(): Promise<void> {
  const winEl = document.querySelector<HTMLElement>(".win");
  if (!winEl) return;
  try {
    const win = getCurrentWindow();
    // 量内容自然高度：.win 平时是 height:100%（跟随窗口），量之前临时改 auto，量完立刻还原。
    // 只触发一次内部 reflow、不触发窗口 resize，浏览器不会在两次 JS 之间绘制，故无露底闪黑。
    const prevH = winEl.style.height;
    winEl.style.height = "auto";
    // scrollHeight 会向下取整（内容真实 737.4px 会被量成 737），窗口按此设高就比内容矮 0.4px，
    // .main 随即出现「只能滚几个像素」的滚动条。改用 getBoundingClientRect 取亚像素值并向上取整，
    // 再留 1px 余量，确保窗口永远不低于内容高度（滚动条只在内容真超出屏幕高时才出现）。
    const contentH = Math.ceil(winEl.getBoundingClientRect().height) + 1;
    winEl.style.height = prevH;
    const maxH = Math.max(WIN_MIN_HEIGHT, window.screen.availHeight);
    const targetH = Math.min(Math.max(contentH, WIN_MIN_HEIGHT), maxH);
    const scale = await win.scaleFactor();
    // 宽度严格固定 960：Windows 外层尺寸含 DWM 阴影会漂移，不读 outerSize().width
    const fixedWidth = Math.round(960 * scale);
    // 向上取整：物理像素换算后不得低于逻辑高度，否则同样会挤出 1px 的假滚动条
    const targetPhysical = Math.ceil(targetH * scale);
    const cur = await win.outerSize();
    if (cur.height !== targetPhysical) {
      await win.setSize(new PhysicalSize(fixedWidth, targetPhysical));
    }
  } catch {
    /* 非 Tauri 环境忽略 */
  }
}

/* ===== 自绘标题栏窗口控制（固定尺寸：无最大化按钮，仅最小化/关闭） ===== */
function initWindowControls(): void {
  const win = getCurrentWindow();
  $("btn-min").addEventListener("click", () => void win.minimize());
  $("btn-close").addEventListener("click", () => void win.close());
}

/* ===== 底部操作 ===== */
function initActions(): void {
  $("btn-add-files").addEventListener("click", () => {
    if (compressing) return;
    void onAddFiles();
  });
  $("btn-add-folder").addEventListener("click", () => {
    if (compressing) return;
    void onAddFolder();
  });
  $("btn-compress").addEventListener("click", () => void onCompress());
  $("btn-clear").addEventListener("click", () => {
    // 压缩/还原中清空会导致完成后整批结果塞回空列表 / 还原结果找不到对应行，直接忽略
    if (compressing || restoring) return;
    files.length = 0;
    selected.clear();
    rowEls.clear();
    render();
  });
  $("btn-restore-selected").addEventListener("click", () => {
    if (compressing) return;
    onRestoreSelected();
  });
  $("btn-restore-all").addEventListener("click", () => {
    if (compressing) return;
    onRestoreAll();
  });
  dropzoneEl.addEventListener("click", () => {
    if (compressing) return;
    void onAddFiles();
  });
}

/* ===== Message（替换 alert） ===== */
const MSG_ICONS: Record<string, string> = {
  success: '<svg viewBox="0 0 24 24"><path d="M22 11.08V12a10 10 0 1 1-5.93-9.14"/><polyline points="22 4 12 14.01 9 11.01"/></svg>',
  info: '<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="10"/><line x1="12" y1="16" x2="12" y2="12"/><line x1="12" y1="8" x2="12.01" y2="8"/></svg>',
  error: '<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="10"/><line x1="15" y1="9" x2="9" y2="15"/><line x1="9" y1="9" x2="15" y2="15"/></svg>',
};

function showMsg(type: "success" | "info" | "error", text: string): void {
  const root = $("msgRoot");
  const el = document.createElement("div");
  el.className = `msg msg-${type}`;
  el.innerHTML = MSG_ICONS[type] || MSG_ICONS.info;
  const copy = document.createElement("span");
  copy.className = "msg-copy";
  copy.textContent = text;
  el.appendChild(copy);
  root.appendChild(el);
  requestAnimationFrame(() => el.classList.add("show"));
  setTimeout(() => {
    el.classList.remove("show");
    setTimeout(() => el.remove(), 300);
  }, 3000);
}

initTheme();
initTabs();
initOutputDir();
initSelection();
initSelectAll();
initActions();
void initAbout();
if (hasTauri) {
  initWindowControls();
  void initProgress();
  void initDragDrop();
  requestFitWindow();
  // 字体（Inter/思源黑体）加载完成后高度可能变化，重新贴合一次
  void document.fonts.ready.then(() => requestFitWindow());
}
render();

/* ===== 原生软件感：禁右键菜单（输入框保留，便于粘贴） ===== */
document.addEventListener("contextmenu", (e) => {
  const t = e.target;
  if (t instanceof HTMLElement && t.closest("input, textarea, [contenteditable]")) return;
  e.preventDefault();
});
