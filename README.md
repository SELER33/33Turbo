# ⚡ TurboDL

一个将 **Rust 高速多线程下载引擎** 与 **Chrome / Edge MV3 浏览器扩展** 合二为一的**单文件可移植下载器**（仅约 **3.89 MB**，零运行库依赖，无 cmd 黑窗）。

针对大陆网络环境下直连/加速下载 **GitHub Release** 等跨境大文件比浏览器慢一个数量级的痛点，TurboDL 复刻并增强了 PCL2 `ModNet` 的核心多线程调度算法，并将全部可视化操作集中在浏览器扩展小窗口内。

---

## 为什么比浏览器原生下载快一个数量级？

1. **强制 HTTP/1.1 真多连接（核心关键）**
   - 浏览器下载 `*.githubusercontent.com` 时默认走 HTTP/2，会把同域名请求折叠复用到 **1 条 TCP 连接**上；在大陆跨境高 RTT + 丢包/单流 QoS 限速环境下，单条 TCP 拥塞窗口极易暴跌。
   - TurboDL 显式启用 `.http1_only()` + `pool_max_idle_per_host(256)`，实打实并行建立最高 **64 条独立 TCP/TLS 连接**，聚合带宽对抗单流限速与丢包。
2. **302 最终 CDN 地址缓存**
   - 首线程不带 `Range` 直接 `GET` 探测文件大小，自动将 302 跳转后的真实 CDN 链接（如 `release-assets.githubusercontent.com`）缓存给所有后续分片线程直连，避免反复握手易阻断的 `github.com` 入口。
3. **动态 40% 尾部窃取 + 自适应扩容**
   - 维护按起始偏移有序的分片链表：当全局速度低于历史均速 85% 且握手队列未拥堵时，自动寻找剩余量最大（最慢）的线程，从其尾部切走 **40%**（最小片 `256 KiB`）交给新连接，避免“99% 长尾卡死”。
4. **激进的慢连接熔断与断点接力**
   - `6s~25s` 自适应首包超时 + 传输中瞬时速度 `< 1 KB/s` 立即主动断开慢连接，50ms 内在精确已下载偏移处拉起新连接接力。
5. **相比传统分片下载器的增强**
   - **随机偏移直写单文件**：在 Windows 上使用 `FileExt::seek_write` 直接并发写入同一 `.turbodl` 临时文件，完成后等待全部句柄释放再原子重命名，不占双倍磁盘空间，无 2 GiB 分片合并内存溢出风险；
   - **Windows 原生 TLS（SChannel）**：自动信任 Windows 系统根证书存储，完美兼容 Watt Toolkit（Steam++）等本地 HTTPS 加速工具。

---

## 核心特性

- **单文件便携**：所有浏览器扩展文件通过 `include_bytes!` 编译进单个 `turbo-dl.exe`，复制到任意电脑或 U 盘，双击即可自动释放并刷新注册表路径。
- **无黑窗静默引擎 + 浏览器一键启停**：采用 `windows_subsystem = "windows"` + Chrome/Edge Native Messaging 宿主机（`com.turbodl.host`），点击扩展弹窗的 **「▶ 启动引擎 / ⏹ 停止」** 即可静默启停后台引擎，**全程不弹 cmd 黑窗**；也支持拦截下载时自动静默唤醒引擎。
- **全部界面集中在浏览器扩展小窗口**：实时彩色多分片进度条、速度/线程监控、手动新建任务、保存目录、并发数（1–64）、限速、代理模式（跟随 Windows 系统代理 / 直连 / 自定义）与接管域名白名单全部集成在扩展弹窗内。

---

## 快速开始（单文件免编译）

### 1. 获取 `turbo-dl.exe`
从本仓库 [Releases](../../releases) 下载单个 `turbo-dl.exe`（约 3.89 MB），放到任意常用目录（或 U 盘）中。

### 2. 双击 `turbo-dl.exe`（一次性便携安装）
双击后**不会弹出黑窗**，程序会自动完成：
1. 在同目录释放内嵌的 `TurboDL-Extension/` 浏览器扩展；
2. 自动为 **Chrome / Edge / Brave / Chromium** 注册 Native Messaging 宿主机（指向当前 `turbo-dl.exe` 路径）；
3. 自动在后台静默启动下载引擎（仅监听 `127.0.0.1:17890`）；
4. 自动将 `TurboDL-Extension` 路径复制到剪贴板并弹出安装引导对话框。

### 3. 在浏览器加载扩展（首次一次性，约 5 秒）
> 说明：受 Windows 正式版 Chrome / Edge 官方安全策略限制，未上架官方商店的离线扩展需由用户手动加载一次。

1. 打开 `edge://extensions` 或 `chrome://extensions`；
2. 开启右上角 **开发者模式**；
3. 点击 **加载已解压的扩展程序** → `Ctrl+V` 粘贴剪贴板中的扩展路径并确认；
4. 点击工具栏 **⚡ TurboDL** 图标即可看到引擎 **运行中**，之后点击 GitHub Release 链接将自动高速接管（本地引擎未启动时亦可自动唤醒，或回退浏览器原生下载）。

---

## 从源码构建与命令行模式

```powershell
# 运行全部单元测试（302 + Range 40% 分片 / Native Messaging 编解码 / 内嵌扩展提取）
cargo test

# 编译单文件可移植 Release 版本
cargo build --release
```

支持的可选命令行子命令：

```powershell
# 静默可移植安装（释放扩展 + 注册宿主机 + 后台启引擎，不弹窗）
.\turbo-dl.exe install --silent

# 干净卸载（停止后台引擎 + 清理浏览器 Native Messaging 注册表项）
.\turbo-dl.exe uninstall

# 命令行直接多线程高速下载单个 URL
.\turbo-dl.exe get "https://github.com/owner/repo/releases/download/v1.0/app.zip" -t 32
```

---

## 项目结构

```text
turbo-dl/
├── Cargo.toml
├── .github/workflows/release.yml  # Tag 推送自动编译并发布 Release
├── src/
│   ├── main.rs                    # 无黑窗入口、Native Host 路由、CLI 子命令
│   ├── config.rs                  # 配置持久化 (~/.turbo-dl/config.json) 与 Windows 系统代理读取
│   ├── downloader.rs              # HTTP/1.1 强制多连接 + 302 缓存 + 40% 窃取 + 慢流熔断 + seek_write
│   ├── manager.rs                 # 任务生命周期管理、取消、重试与打开目录
│   ├── server.rs                  # 本地 127.0.0.1 Axum RPC API 与优雅关闭
│   ├── native_host.rs             # Chrome/Edge Native Messaging 协议与无黑窗脱离拉起
│   └── portable.rs                # 内嵌扩展自解压、剪贴板/引导弹窗与一键卸载
└── extension/                     # Chrome / Edge MV3 浏览器扩展（编译时内嵌进 exe）
    ├── manifest.json
    ├── background.js
    ├── popup.html / popup.css / popup.js
    └── icons/
```

## License

[MIT](LICENSE)
