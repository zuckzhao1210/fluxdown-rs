# <img src="ui/icon.png" width="36" height="36" alt=""> FluxDown RS

<p align="center">
  <strong>轻量、高性能的 Windows 多线程下载器（Rust + Tauri v2）</strong><br>
  极简体积 · 原生内核 · 自适应分片窃取 · HLS 流媒体下载 · 浏览器下载接管
</p>

<p align="center">
  <a href="https://github.com/zuckzhao1210/fluxdown-rs/releases">
    <img src="https://img.shields.io/github/v/release/zuckzhao1210/fluxdown-rs?style=flat-square" alt="Release">
  </a>
  <a href="https://github.com/zuckzhao1210/fluxdown-rs/blob/main/LICENSE">
    <img src="https://img.shields.io/github/license/zuckzhao1210/fluxdown-rs?style=flat-square" alt="License">
  </a>
  <a href="https://github.com/zuckzhao1210/fluxdown-rs/actions/workflows/ci.yml">
    <img src="https://img.shields.io/github/actions/workflow/status/zuckzhao1210/fluxdown-rs/ci.yml?style=flat-square&label=CI" alt="CI">
  </a>
  <img src="https://img.shields.io/badge/platform-Windows%20x64-0078D6?style=flat-square" alt="Platform">
</p>

---

**FluxDown RS** 是基于 **Rust + Tauri v2** 构建的现代 Windows 多线程下载器。它采用零构建的原生 HTML/CSS/JS 前端与高性能异步 Rust 内核，安装包体积极小，并完整配套 Chrome / Edge MV3 浏览器扩展与 Native Messaging 桥接程序，支持无缝接管浏览器下载与网页视频保存。

## 核心特性

- **自适应多线程下载引擎**
  - 支持 HTTP Range 动态分片与**分片窃取（Work-Stealing）**调度、512 KiB 网络/磁盘双缓冲读写流水线、共享连接池与无锁限速器，依据实时吞吐、服务器繁忙响应与剩余时间动态扩缩并发。
  - 支持安全的断点续传（已开始写入的分段完成后保存断点）与任务内重定向复用；链接失效时可重新走原始地址刷新。
- **HLS（`.m3u8`）流媒体并发下载**
  - 支持主播放列表清晰度变体探测、有界流式并发拉取以及 **AES-128** 加密流自动解密与合并。
- **浏览器扩展无缝接管（Chrome / Edge MV3）**
  - 自动拦截浏览器下载并转交客户端，内置签名直链识别规则与网页视频嗅探。
  - 通过 Native Messaging Host（`com.fluxdown.host`）与桌面端通信，NSIS 安装包自动完成注册与卸载清理。
- **精悍工具风桌面体验与空闲低内存**
  - 紧凑高密度无边框界面（支持 `Ctrl+N` / `Ctrl+F` / `Delete` / `Esc` 快捷操作），支持跟随系统 / 浅色 / 深色主题、系统托盘驻留以及按需启停的独立悬浮进度条（空闲自动释放 WebView 进程与连接池内存）。
  - 支持**文件自动分类**、**剪贴板链接监听**、**通配符批量新建任务**、**全局限速**、**HTTP / SOCKS 代理**、**定时任务**、**MD5 / SHA-256 哈希校验**、**Windows 原生分享**以及下载完成后自动执行动作（关机 / 休眠 / 睡眠 / 退出 / 提示音）。
  - 敏感凭据使用 Windows DPAPI 本地加密持久化存储。

## HTTPS 证书验证

在「设置 → 网络 → 验证 HTTPS 证书」切换并保存。新安装和旧版升级均默认开启。设置适用于 FluxDown 自身发起的下载和 HLS 探测，浏览器自行处理的请求遵循浏览器设置。进行中的任务沿用启动时的选项，可暂停后继续以应用新设置。

关闭后将跳过服务器证书和主机名检查，存在下载内容被替换或登录凭据泄露的风险。仅在可信环境中临时排障，完成后恢复验证。

## 快速安装

前往 [Releases 页面](https://github.com/zuckzhao1210/fluxdown-rs/releases) 下载最新版本的桌面客户端与浏览器扩展：

### 1. 安装桌面客户端（二选一）

- 下载 [Windows x64 安装版](https://github.com/zuckzhao1210/fluxdown-rs/releases/download/v2.3.0/FluxDown_2.3.0_x64-setup.exe) 并运行。安装程序会自动注册 Native Messaging Host。
- 下载 [Windows x64 便携版](https://github.com/zuckzhao1210/fluxdown-rs/releases/download/v2.3.0/FluxDown_2.3.0_windows_x64_portable.zip)，解压后运行 `FluxDown.exe`。如需配合浏览器扩展使用，可在应用内或命令行执行 `FluxDown.exe --register-host` 注册桥接。

> 系统要求：Windows 10 / 11 (x64)，需已安装 Microsoft Edge WebView2 Runtime（Windows 11 默认内置）。

### 2. 安装浏览器扩展（Chrome / Edge）

1. 下载 [FluxDown 浏览器扩展 v1.0.4](https://github.com/zuckzhao1210/fluxdown-rs/releases/download/v2.3.0/FluxDown-Extension_1.0.4.zip) 并解压到固定目录，也可以直接使用客户端安装目录下的 `resources\extension` 文件夹。
2. 打开浏览器的扩展管理页面：
   - Chrome：`chrome://extensions/`
   - Edge：`edge://extensions/`
3. 开启右上角（或左侧）的 **开发者模式**。
4. 点击 **加载已解压的扩展程序**，选择解压后的扩展目录即可完成安装。

> 下载文件时可使用 Release 中的 `SHA256SUMS.txt` 校验文件完整性。

## 找回下载任务（2.1.0 起）

从任务列表移除文件时，默认保留已下载的本地文件。勾选“同时将已完成的本地文件移至 Windows 回收站”后，FluxDown 会尝试回收文件。未完成的任务会停止并清理临时数据。

| 情况 | 操作 | 结果 |
| --- | --- | --- |
| 只移除了任务 | 已删除 → 还原 | 原文件保留，记录回到已完成，无需联网 |
| 文件在 Windows 回收站 | 已删除 → 还原 | 找回原文件并恢复记录，遇到同名文件自动另存 |
| 文件在资源管理器中被删除 | 已完成 → 检查本地文件与回收站 | 能确认文件身份时可还原，已清理时可重新下载 |
| 原文件丢失、被替换或任务未完成 | 重新下载 | 立即重新排队，从头下载，保留原下载参数。链接过期时可在失败任务详情更新链接 |
| 只想删除历史记录 | 已删除 → 清除记录或清空记录 | 永久移除所选记录和保存的请求信息，保留本地文件及系统回收站内容 |

支持多选。批量还原只处理可还原项。搜索后清除记录仅影响匹配项。已删除记录不参与全部开始、下载调度或完成后动作。

下载地址和请求头继续使用 Windows DPAPI 加密保存。需要彻底清除这些信息时，请清除对应记录。旧版本已经移除且没有保存的任务无法追溯。无法确认文件身份或无法安全回收时，程序会保留现有文件。

## 目录结构

```text
fluxdown-rs/
├── src-tauri/          # Rust 后端：自适应多线程引擎、HLS 引擎、队列调度、Tauri v2 窗口与托盘、NSIS 打包配置
│   ├── src/
│   │   ├── engine/     # transfer（分片窃取/断点）、hls（m3u8/AES-128）、output、benchmark
│   │   ├── bridge.rs   # Native Messaging 通信桥接
│   │   ├── queue.rs    # 任务队列与并发调度
│   │   ├── model.rs    # 任务模型、分类规则、通配符展开、剪贴板过滤
│   │   ├── storage.rs  # DPAPI 加密持久化存储
│   │   ├── progress.rs # 悬浮进度条状态管理
│   │   ├── share.rs    # Windows 原生分享集成
│   │   └── win.rs      # Windows 代理、注册表、电源动作等系统调用
│   └── nsis/           # NSIS 安装/卸载钩子（自动注册/注销 Native Messaging Host）
├── ui/                 # 零构建原生 HTML/CSS/JS 前端界面与悬浮进度窗口
├── extension/          # Chrome / Edge MV3 浏览器接管扩展
└── bridge/             # Native Messaging Host 桥接可执行文件与清单
```

## 从源码构建

### 环境要求

- Windows 10 / 11 (x64)
- Rust 工具链（Stable，edition 2021）
- 如需构建 NSIS 安装包：安装 Tauri CLI（`cargo install tauri-cli --version "^2"`）

### 编译与测试

```powershell
cd src-tauri

# 运行单元测试
cargo test

# 构建 Release 二进制（产物位于 src-tauri/target/release/FluxDown.exe）
cargo build --release

# 构建 NSIS 安装包（需安装 cargo-tauri）
cargo tauri build
```

### 本地多线程测速基准

在 `src-tauri` 目录下运行：

```powershell
cargo test --lib range_benchmark -- --ignored --nocapture
```

基准测试使用本地 64 MiB 测试文件，分别测量直链与延迟 15 ms 的重定向入口；每种线程配置运行三次，计时涵盖下载与文件落盘发布，并在完成后逐字节校验。测试结果用于同机同构建模式下的回归对比，实际公网速度仍取决于网络线路与目标服务器策略。

## 参与贡献

欢迎提交 Issue 或 Pull Request！请先阅读 [CONTRIBUTING.md](CONTRIBUTING.md) 了解开发与提交规范。

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。
