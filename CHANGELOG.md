# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [2.0.1] - 2026-12-22

### Changed
- 桌面端、系统托盘和 Chrome / Edge 扩展统一使用 FD 图标。闪电构成 F，D 中的留白形成下载箭头。
- 浏览器扩展更新至 v1.0.4，保留原有扩展 ID 和权限。

## [2.0.0] - 2026-12-19

### Added
- **Rust + Tauri v2 原生桌面客户端**：极简安装包体积与低内存占用，支持自定义无边框窗口、系统托盘与独立悬浮进度条。
- **自适应多线程下载引擎**：支持 HTTP Range 动态分片与分片窃取、断点续传、任务内重定向复用以及本地 64 MiB 吞吐基准测试。
- **HLS（m3u8）流媒体并发下载**：支持清晰度变体探测、分片并发拉取及 AES-128 解密合并。
- **丰富的任务管理与效率工具**：支持文件自动分类、剪贴板链接监听、通配符批量生成任务、限速、HTTP/SOCKS 代理、定时任务、下载完成后自动动作（关机/休眠/睡眠/退出/提示音）、MD5/SHA-256 校验以及 Windows 原生分享。
- **Chrome / Edge MV3 浏览器扩展（v1.0.3）与 Native Messaging 桥接**：支持浏览器下载自动接管、签名直链识别与网页视频嗅探；NSIS 安装包自动注册和卸载 Native Messaging Host。
