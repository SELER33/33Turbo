# 33Turbo v1.2.0 回归验证

Windows 安装 Rust stable、MSVC 工具链和 Node.js 22+。在仓库根目录运行 `.\test-local.ps1`，依赖已缓存时可附加 `-Offline`。构建使用 Cargo.lock，无需额外 npm 包。

- 37 项 Rust 测试覆盖下载调度、安全、音视频解析、缓存完整性和 AI 配置备份还原。
- 11 项扩展模拟测试覆盖浏览器接管、超时回退、真实点击要求、媒体识别和批量解析。
- 3 项 MCP 子进程测试覆盖初始化、工具发现、格式错误及非法输入。
- 8 项端到端测试执行 Debug 引擎和本地 HTTP 服务，覆盖 HLS、DASH、音视频双轨跨进程恢复、换链、取消清理、CLI 镜像、AI 配置及六个 MCP 工具。测试用的 TURBO_TEST_HOME 仅在 Debug 构建生效，勿将测试目录指向日常配置。
- `node --test tests/browser.test.cjs` 在已安装的 Chrome 和 Edge 中分别运行真实弹窗页面，使用全新临时配置及模拟扩展 API。设置 REQUIRE_BROWSERS=1 可要求两者均在场。实际商店安装、Native Messaging 和真实站点权限仍需独立验收。
- `node tests/soak.cjs 3600` 在 Debug 构建后持续执行一小时的 MCP 进程压力测试，采样私有内存并检查响应 ID。32 MiB 增长阈值用于发现回归，不能排除所有内存泄漏。

分支与 PR 运行测试工作流。标签发布前运行 Rust、扩展及 Release MCP 测试。Cloud CI 附件与本地构建的 SHA-256 可能不同。
