# 33Turbo 本地回归测试

流媒体改造建议见 [STREAMING-RESUME.md](STREAMING-RESUME.md)。

## Windows 本地运行

使用 Rust stable、MSVC 构建工具和 Node.js 22 或更高版本。无需安装 npm 依赖。在副本根目录的 PowerShell 中运行以下命令。

```powershell
.\test-local.ps1
```

Cargo 依赖已经缓存时可使用 `.\test-local.ps1 -Offline`。脚本使用锁文件，任一阶段失败即停止。测试目录默认在 target 下，支持通过 CARGO_TARGET_DIR 指向独立的构建目录。

| 范围 | 项数 | 校验内容 |
| --- | ---: | --- |
| Rust | 34 | 原有 32 项，加上本地 HTTP 中断重试和测试数据隔离 |
| 扩展 | 10 | 在 Node VM 中执行实际扩展脚本，模拟 Chrome API、DOM 和引擎响应，覆盖接管、回退、POST 放行、可信点击、弹窗、批量导入、媒体识别、版本与链接 |
| MCP | 3 | 启动本次构建的真实 Windows 子进程，检查握手、工具列表、通知、异常协议消息和非法下载参数 |

HTTP 测试以单线程下载 16 MiB 的确定性数据，服务器发送 256 KiB 后断流。测试要求出现非零偏移的 Range 请求并逐字节检查成品。Rust 单元测试通过 cfg(test) 将配置、断点、日志等重定向到测试构建目录，不改变正式程序路径。MCP 用例只执行协议和输入校验，不提交有效下载任务。

## 工作流

- .github/workflows/test.yml 在分支推送、拉取请求或手动触发时运行同一脚本，只有读取仓库权限。
- .github/workflows/release.yml 在打包前运行 Rust 和扩展测试，构建后对 Release 可执行文件运行相同的 MCP 测试。失败会阻止后续打包。
- 本地验证不触发 GitHub Actions。线上运行、真实浏览器安装与权限交互、六个工具的完整业务链路、长时间压力测试和流媒体跨进程续传仍需单独验收。

## 手工浏览器验收

使用独立浏览器配置和测试环境加载 extension 目录。检查离线下载按钮的目标与失败回退页，确认安装包不会被重复接管。分别验证直链、POST 表单、黑名单、引擎拒绝接管、浏览器重启后媒体列表恢复。操作前确保没有真实用户下载任务。
