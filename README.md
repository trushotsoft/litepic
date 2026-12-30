<div align="center">

# 轻图 LitePic

轻图 LitePic 是 Windows 桌面端图片批量压缩与格式转换工具，支持按压缩级别或目标大小压缩，并可在 JPEG/PNG/WebP 之间互转。

</div>

[下载 v1.2.0](https://github.com/TrushotSoft/litepic/releases/latest/download/litepic.exe) · [版本发布](https://github.com/TrushotSoft/litepic/releases) · [更新日志](./CHANGELOG.md) · [反馈问题](https://github.com/TrushotSoft/litepic/issues)

![轻图 LitePic 主界面](./images/preview.png)

*界面截图基于 v1.2.0 界面，未加载文件。*

---

## 快速开始

1. 下载 `litepic.exe` 后双击运行。程序为单个可执行文件，无需安装。
2. 将图片或文件夹拖入窗口，或点「添加文件」「添加文件夹」。
3. 选择压缩方式。「默认压缩」保留原格式；「自定义压缩」可设置输出模式、输出格式、压缩级别与最大尺寸；「压缩至指定大小」需填写目标大小并选择取舍策略。
4. 点「开始压缩」，列表逐项显示原大小、新大小与节省比例。
5. 勾选「自动备份原图」后，压缩完成后可在列表中选中文件，点「还原选中项」或「全部还原」恢复原图。

> 「默认压缩」始终覆盖原图；「自定义压缩」在「输出模式」为「原地覆盖」时同样覆盖原图。处理前请勾选「自动备份原图」，或将「自定义压缩」的输出模式改为「指定目录」。

---

## 功能

| 功能 | 说明 |
| --- | --- |
| **批量压缩** | 拖入多张图片或文件夹，统一设置后批量处理 |
| **压缩方式** | 默认压缩、自定义压缩与压缩至指定大小三档 |
| **自定义参数** | 输出模式、输出格式、压缩级别、最大尺寸与是否包含子文件夹 |
| **格式互转** | 可读取 JPEG、PNG、WebP、GIF、BMP 与 ICO，输出为 JPEG、PNG 与 WebP |
| **体积对比** | 压缩前后大小与节省比例对照 |
| **原图备份** | 开启后保留原图，可逐项或全部还原 |

---

## 使用边界

- 「自定义压缩」在「输出模式」为「指定目录」时，结果写入指定目录，原图保持不变，也不生成备份。
- 压缩级别中的「无损」不降低画质，其余档位为有损压缩，体积与画质的取舍因图而异。
- 图片已高度压缩时，再次压缩空间有限；可改用「压缩至指定大小」，或输出为 WebP。

> 对画质有严格要求的图片，应先在少量文件上验证效果，再批量处理。

---

## 运行要求

| 项目 | 要求 |
| --- | --- |
| 系统 | Windows 10 及以上，64 位 |
| 内存 | 512 MB 及以上 |
| 磁盘 | 可用空间 100 MB 以上 |
| WebView2 | 需具备 WebView2 运行时，Windows 11 已自带，Windows 10 通常已随 Microsoft Edge 安装 |

---

## 从源码构建

1. 准备 Windows 10/11、Node.js 22 及以上、Rust 稳定版工具链（MSVC）、Visual Studio 生成工具（勾选「使用 C++ 的桌面开发」与 Windows SDK）及 WebView2 运行时。
2. 在仓库根目录执行 `npm install`。
3. 运行 `build.bat`，产物位于 `build\litepic.exe`。

首次编译需下载并编译 Rust 依赖，耗时数分钟至数十分钟。`src-tauri/.cargo/config.toml` 已配置静态链接 MSVC 运行库，产物不依赖 `VCRUNTIME140.dll`。非标准 Cargo 环境下若 `mozjpeg-sys` 编译失败，可按 `patches/mozjpeg-sys.patch` 为上游 2.2.3 的 `src/build.rs` 应用补丁。

---

## 反馈

请在 [Issues](https://github.com/TrushotSoft/litepic/issues) 中注明系统版本、操作步骤与报错原文。截图请遮盖客户资料，勿上传原始图片。

---

## 许可

本项目采用 [MIT](./LICENSE) 许可。第三方组件声明见 [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md)，许可证全文见 [licenses/](./licenses/)。

群像设计工作室 TrushotSoft · hi@qunxiang.com.cn
