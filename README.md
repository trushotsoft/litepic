<div align="center">

# 轻图 LitePic

批量压缩图片，可按压缩级别或目标大小控制文件体积，支持 JPEG、PNG 与 WebP 互转。

[下载最新版](https://github.com/TrushotSoft/litepic/releases/latest) · [更新日志](./CHANGELOG.md) · [反馈问题](https://github.com/TrushotSoft/litepic/issues) · [全部软件](https://www.qunxiang.com.cn/products/)

</div>

![轻图 LitePic 主界面](./images/preview.png)

*轻图 v1.2.0 · 未加载文件时的主界面*

## 快速开始

> 「默认压缩」与「压缩至指定大小」都会覆盖原图；「自定义压缩」在「输出模式」为「原地覆盖」时同样覆盖。处理前请保持「自动备份原图」开启（默认开启；「压缩至指定大小」始终备份），或将「自定义压缩」的输出模式改为「指定目录」。

1. 打开[最新版发布页](https://github.com/TrushotSoft/litepic/releases/latest)，在 **Assets** 中下载以 `LitePic-setup-` 开头的安装包，双击运行并按向导完成安装。
2. 启动轻图，将图片或文件夹拖入窗口，也可点「添加文件」或「添加文件夹」。
3. 选择压缩方式。「默认压缩」保持原名称、原格式；「自定义压缩」可设置输出模式、输出格式、压缩级别与最大尺寸；「压缩至指定大小」需填写目标大小与取舍策略。
4. 点「开始压缩」，列表逐项显示原大小、新大小、节省比例与状态。
5. 已备份的文件在列表中勾选后，可点「还原选中项」或「全部还原」恢复原图。

## 功能

| 功能 | 说明 |
| --- | --- |
| **批量压缩** | 拖入多张图片或文件夹，统一设置后批量处理 |
| **压缩方式** | 默认压缩、自定义压缩与压缩至指定大小三档 |
| **自定义参数** | 输出模式、输出格式、压缩级别、最大尺寸与包含子文件夹 |
| **格式互转** | 可读取 JPEG、PNG、WebP、GIF、BMP 与 ICO，输出 JPEG、PNG 或 WebP |
| **体积对比** | 逐项显示原大小、新大小与节省比例 |
| **原图备份** | 开启后保留原图，可逐项或全部还原 |

## 使用边界

- 「默认压缩」与「压缩至指定大小」均原地覆盖；前者是否备份由「自动备份原图」开关决定（默认开启），后者始终自动备份、不提供关闭选项。「自定义压缩」选择「指定目录」时原图保持不变，也不生成备份；指定目录中已有同名文件时自动追加 `_1`、`_2` 序号，不覆盖已有文件。
- 备份保存在原图所在目录的 `backup` 子目录；加载文件夹时会跳过该目录，避免把备份当作新图片再次压缩。
- 默认压缩对 PNG 为无损优化，对 WebP 为无损重编码，对 JPEG 以质量 100 重新编码，对 GIF 逐帧重编码（保留动画）；「自定义压缩」的「无损」为最高质量档，保持 PNG 时为无损优化，输出 JPEG 或 WebP 时仍是有损重编码。
- 同格式压缩后体积未减小时，保留原文件不改写（列表「节省」列显示「已最优」）。动图 WebP 与 APNG 在保持原格式重编码时会跳过并提示，避免丢失动画帧。
- BMP 与 ICO 仅在「默认压缩」下原样保留；「自定义压缩」与「压缩至指定大小」需将其输出为 JPEG、PNG 或 WebP。
- 「压缩至指定大小」受图片内容与格式影响，不保证精确命中目标体积，可结合取舍策略与输出格式调整。

> 对画质有严格要求的图片，应先在少量文件上验证效果，再批量处理。

## 运行要求

| 项目 | 要求 |
| --- | --- |
| 系统 | Windows 10 及以上，64 位 |
| 内存 | 512 MB 及以上 |
| 磁盘 | 可用空间 100 MB 以上 |
| WebView2 | 需具备 WebView2 运行时，Windows 11 已自带，Windows 10 通常已随 Microsoft Edge 安装 |

## 从源码构建

1. 准备 Windows 10/11、Node.js 22 及以上、Rust 稳定版工具链（MSVC）、Visual Studio 生成工具（勾选「使用 C++ 的桌面开发」与 Windows SDK）及 WebView2 运行时。
2. 在仓库根目录执行 `npm install`。
3. 运行 `build.bat`，产物位于 `build\litepic.exe`。

首次编译需下载并编译 Rust 依赖，耗时数分钟至数十分钟。`src-tauri/.cargo/config.toml` 已配置静态链接 MSVC 运行库，产物不依赖 `VCRUNTIME140.dll`。非标准 Cargo 环境下若 `mozjpeg-sys` 编译失败，可按 `patches/mozjpeg-sys.patch` 为上游 2.2.3 的 `src/build.rs` 应用补丁。

## 反馈

请在 [Issues](https://github.com/TrushotSoft/litepic/issues) 中注明软件版本、系统版本、操作步骤与报错原文。截图请遮盖客户资料，勿上传原始图片。

## 许可

本项目采用 [MIT](./LICENSE) 许可。第三方组件声明见 [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md)，许可证全文见 [licenses/](./licenses/)。

---

群像设计工作室 · [hi@qunxiang.com.cn](mailto:hi@qunxiang.com.cn)
