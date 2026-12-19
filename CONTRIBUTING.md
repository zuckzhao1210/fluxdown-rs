# 贡献指南 (Contributing Guide)

感谢你关注并参与 **FluxDown RS** 的开发！以下是参与贡献的基本流程与规范。

## 开发环境要求

- **操作系统**：Windows 10 / 11 (x64)
- **Rust 工具链**：`rustup`（Stable，edition 2021）
- **WebView2 Runtime**：Windows 11 默认内置，Windows 10 需安装 Microsoft Edge WebView2
- **Tauri CLI（打包安装包时）**：`cargo install tauri-cli --version "^2"`

## 本地开发与测试

```powershell
# 克隆仓库
git clone https://github.com/zuckzhao1210/fluxdown-rs.git
cd fluxdown-rs

# 运行 Rust 单元测试
cd src-tauri
cargo test

# 运行本地多线程 Range 吞吐基准测试
cargo test --lib range_benchmark -- --ignored --nocapture

# 构建 Release 二进制
cargo build --release
```

前端位于 `ui/` 目录，采用零构建原生 HTML/CSS/JS；浏览器扩展位于 `extension/` 目录，可直接在 Chrome/Edge 扩展管理页面以「开发者模式 -> 加载已解压的扩展程序」进行调试。

## 提交与 Pull Request 规范

1. 从 `main` 分支切出独立的功能或修复分支（如 `feat/xxx`、`fix/xxx`）。
2. 提交信息建议遵循 [Conventional Commits](https://www.conventionalcommits.org/)：
   - `feat:` 新增功能
   - `fix:` 修复问题
   - `docs:` 文档更新
   - `refactor:` 代码重构
   - `test:` 测试相关
   - `chore:` 构建或工程杂项
3. 提交 PR 前请确保 `cargo test` 全部通过，且不要将 `src-tauri/target/` 或 `dist/` 等构建产物提交到仓库。
4. 在 PR 描述中简要说明变更动机、实现方式及验证步骤。

## 问题反馈

如遇到 Bug 或有新功能建议，欢迎在 [Issues](https://github.com/zuckzhao1210/fluxdown-rs/issues) 中使用对应模板提交反馈。
