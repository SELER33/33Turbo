# 33Turbo 回归验证

## v1.7.0 STB

使用下面的优化测试构建命令。调试断言负责隔离下载配置，请勿使用日常安装的程序测速。

启用门槛检查时共 14 项。新增的 `veryWeak` 用 4 MiB 文件、每连接 128 KiB/s、220 ms 响应延迟。该项只记录实测值，原有门槛不变。`BENCH_THREADS` 可在 1–64 范围内限制测试引擎，默认 32。启动时的可用内存、并发任务和服务器退避仍会限制实际连接数。

### Chrome 对照

可选的 `@chrome` 只支持本地普通文件。默认查找 Windows 版 Chrome，也可设置 `BENCH_CHROME` 为浏览器的绝对路径。测试使用独立临时配置与回环调试端口，退出时清理配置和下载文件。请先按下方命令构建本版和对照引擎。

```powershell
$env:GATES = '0'
$env:ROUNDS = '3'
$env:CASES = 'local_1GiB,weak_66_35,shared,veryWeak'
node tests/throughput.cjs '@chrome' target/control164.exe target/bench/debug/Turbo-DL.exe > target/three.jsonl
```

各轮轮换客户端顺序。Chrome 从已启动的空白配置发起下载，计时到浏览器发出下载完成事件。引擎从创建 CLI 子进程计到退出，包含进程启动、写入、同步和最终交付。每轮额外核对文件大小和 SHA-256，外部校验在计时之后执行。

### 分阶段记录

- `firstRequestMs` 与 `lastCloseMs` 是从本次外部计时起点到服务端收到首个文件请求、最后一个文件响应关闭的时间。服务端的响应关闭时间可能早于客户端读完。
- 启用调试断言且设置 `TURBO_TEST_HOME` 与 `TURBO_TEST_TIMING` 时，引擎对已知长度的 HTTP 普通文件额外输出四个阶段，只有耗时，不写入地址、路径或请求头。
- `toLastQueueMs` 统计从引擎内部开始到最后一段数据进入队列的时间，包含接收期间的写盘等待。`drainMs` 包含剩余队列、工作线程退出和提前同步的收尾。`syncMs` 包含最终同步与长度检查。`verifyPublishMs` 包含可选哈希校验与最终文件交付。阶段计时与外部计时起点不同。
- 断线回归使用本机服务器，覆盖明确禁止或静默忽略 Range、未知总长度、文件标识变化、重复断线、延迟重试和等待期间取消。多镜像、带有效断点的续传以及媒体分片仍使用各自的恢复逻辑。

### 构建与验收

依赖已缓存时使用离线构建，测试需要 Node.js 22+，并需为 1 GiB 样本和输出文件留出内存和磁盘空间。

Windows PowerShell 下分别在两个源码目录执行构建，将对照组 `ff594f0` 的可执行文件复制为 1.7.0 目录的 `target/control164.exe`。最后四行仅在 1.7.0 目录运行。

```powershell
$env:RUSTFLAGS = '-C opt-level=3 -C debug-assertions=on'
cargo build --offline --locked --target-dir target/bench
$env:GATES = '1'
Remove-Item Env:CASES,Env:BENCH_THREADS -ErrorAction SilentlyContinue
$env:ROUNDS = '3'
node tests/throughput.cjs target/control164.exe target/bench/debug/Turbo-DL.exe > target/ab.jsonl
```

Linux 上解压源码包后进入项目目录运行。下面的命令对单个引擎核验门槛，需已备好 Rust、Node.js 和 native-tls 所需的 OpenSSL 开发库。

```bash
RUSTFLAGS="-C opt-level=3 -C debug-assertions=on" cargo build --offline --locked --target-dir target/bench
GATES=1 ROUNDS=3 node tests/throughput.cjs target/bench/debug/Turbo-DL > target/linux.jsonl
```

启用 `GATES=1` 会增加 1 GiB 本机下载和 66.35 MiB 弱网重放。脚本对最后一个可执行文件执行门槛检查，每轮交替程序顺序。标准输出逐行记录结果，标准错误输出门槛和未达标项。少于三轮、缺少必测场景、发现文件错误或未达标时返回非零退出码。未设置 `GATES` 时仍运行常规场景。

单源回归检查大于 8 MiB 的末段能否用一个 Range 完成，镜像分块检查 4–64 MiB 边界。调度器测试覆盖高速限制、同源缓存补位、平台期 2/4/8 秒退避和恢复。HLS 与 DASH 都会主动暂停并重启，验证损坏分片按需重下。另保留 HLS 意外中断恢复测试。

可选解码检查使用带 libx264 和 AAC 的 PyAV（本次为 19.1.0）。在未启用 Python 优化模式的环境运行 `python tests/media-playback.py target/bench/debug/Turbo-DL.exe`。脚本通过本地 HTTP 下载两组双轨分片，重新解码成品，逐帧核对时间戳、视频亮度平面摘要和音频采样数。此依赖仅供测试。

## 下载速度对照测试

[查看基于 v1.6.3 STB 的三轮对照结果](docs/download-performance.md)

在 Windows 上单独编译对照组和候选引擎，保持 Rust 版本、Cargo.lock、优化选项、磁盘和线程上限一致。先运行正确性测试。测速时关闭其他编译和大流量任务，以免互相影响。此脚本只访问本机临时 HTTP 服务，不需要任何网站账号。

在两份代码各自的项目目录中，使用以下 PowerShell 命令编译。开启调试断言是为了让引擎采用隔离的测试配置。两份测试程序都不要用于日常安装和发布。

```powershell
$env:CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS = 'true'
cargo build --release --locked --offline
Remove-Item Env:CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS
```

将两次构建得到的 `target/release/Turbo-DL.exe` 分别复制到候选项目的 `target/base.exe` 和 `target/candidate.exe`。如果已配置 `CARGO_TARGET_DIR`，请从对应的构建目录取文件。然后在候选项目目录中运行以下命令。

```powershell
$env:ROUNDS = '3'
node tests/throughput.cjs target/base.exe target/candidate.exe | Tee-Object target/comparison.jsonl
```

每轮交换先后顺序。默认覆盖单连接限速、快慢混合、大文件、长延迟、共享带宽、拒绝分段、本机不限速、小文件、HLS、DASH 和慢镜像。可以用 `$env:CASES='perStream,shared'` 选择部分场景。每项启动一次真实 CLI 下载，线程上限为 32。由引擎完成文件写入和交付，进程退出后停止计时，再由脚本独立核对长度和 SHA-256。任何失败都会让脚本报错退出。媒体用例使用合成字节检查分片顺序和拼接，不验证播放器解码。

按场景、程序分别统计 `ms` 的中位数。每行同时记录文件请求数 `requests`、同时打开的文件请求峰值 `peak` 和模拟服务写入响应的数据量 `sentMiB`。后者包含被舍弃的预读数据，媒体清单和没有响应的镜像请求不计入。服务端写入量不能当作实际网络计费流量。比较时同时检查流量成本、连接峰值与文件正确性，不能把本地模拟结果外推到所有公网下载。

Windows 安装 Rust stable、MSVC 工具链和 Node.js 22+。在仓库根目录运行 `.\test-local.ps1`，依赖已缓存时可附加 `-Offline`。构建使用 Cargo.lock，无需额外 npm 包。

- Rust 测试覆盖下载调度、安全、音视频解析、缓存完整性和 AI 配置备份还原。
- 扩展模拟测试覆盖备用线路筛选、安装按钮显示条件、浏览器接管、超时回退、真实点击要求、媒体识别和批量解析。
- 3 项 MCP 子进程测试覆盖初始化、工具发现、格式错误及非法输入。
- 端到端测试执行 Debug 引擎和本地 HTTP 服务，覆盖拖动排序后的实际启动顺序、失效目标保护、跨端口引擎复用、忙时关闭保护、HLS、DASH、音视频双轨跨进程恢复、换链、取消清理、CLI 镜像、AI 配置及六个 MCP 工具。测试用的 TURBO_TEST_HOME 仅在 Debug 构建生效，勿将测试目录指向日常配置。
- `node --test tests/browser.test.cjs` 在已安装的 Chrome 和 Edge 中分别运行真实弹窗页面，使用全新临时配置及模拟扩展 API。设置 REQUIRE_BROWSERS=1 可要求两者均在场。实际商店安装、Native Messaging 和真实站点权限仍需独立验收。
- `node tests/soak.cjs 3600` 在 Debug 构建后持续执行一小时的 MCP 进程压力测试，采样私有内存并检查响应 ID。32 MiB 增长阈值用于发现回归，不能排除所有内存泄漏。

分支与 PR 运行测试工作流。标签发布前运行 Rust、扩展、引擎端到端、浏览器弹窗、更新验签与回滚及 Release MCP 测试。Cloud CI 附件与本地构建的 SHA-256 可能不同。

运行 `./tests/update.test.ps1` 验证签名、版本绑定、篡改和错误密钥。运行 `./package-stores.ps1` 构建商店包。Chrome 商店正式分配的 ID 必须与受信列表匹配，提交前核验。

标签构建结束后，在持有 Windows 发布密钥的受信电脑上核对 GitHub 构建来源及 SHA-256，然后运行 `./sign-update.ps1 -Binary ./33Turbo.exe -Version 1.5.1` 并把 33Turbo.exe.sig 附加到对应发行版。密钥仅在发布账户的 Windows CNG 中。更换密钥前需要先通过当前密钥发布信任新公钥的过渡版。

可在本地运行 `node tests/installed.cjs`，对临时浏览器配置加载未打包的 MV3 扩展。部分浏览器发行渠道不接受命令行加载，未确认时脚本返回失败。扩展加载与商店审核是独立步骤。

## v1.5.2 security regression coverage

Run ./test-local.ps1 -Offline on Windows. The engine suite checks migration across restarts, credential stripping with real file output, separate MCP clients, browser visibility, private destinations and redirected media requests. Debug builds allow a single fixture loopback origin when TURBO_TEST_HOME and TURBO_TEST_PUBLIC_ORIGIN are both set. Release builds have no fixture exception.

## v1.5.3

The Windows engine suite mixes paused and queued tasks, moves them across states, deletes a pending item, restarts twice and checks request order and file contents with one available slot. Browser tests drag a paused row above a waiting one. Start all uses one scheduler request and skips expired media.

## v1.6.0 媒体识别

- `node --test tests/extension.test.cjs tests/browser.test.cjs` 检查按集数和画质分组、错误页过滤、分片折叠、来源匹配、深度探测预算、播放器信息、独立画质和批量提交。浏览器用例在临时配置中执行本地脚本。
- `./test-local.ps1` 使用独立目录和本地服务器，按 HLS 及 DASH 类型下载无后缀清单，核对落盘文件的长度与分片字节。
- 手动加载解压扩展后，在有权访问的媒体页面播放视频。确认播放项置顶、动态添加的资源自动出现，点击「深度嗅探」后可检查更多来源。设置最小大小时，大小未知的清单仍可见。暂停本站嗅探后列表应清空，重新启用并播放后可再次发现媒体。

## v1.6.1

引擎回归使用本地 HTTP 服务，逐字节核对两个连续 DASH Period 的输出，并验证时间缺口和未结束 HLS 返回失败。弹窗回归模拟画质读取失败，重试恢复时必须派发 720p 地址，连续失败时不得派发下载。合并前后的字节数检查无法验证源站省略的片段或保证解码兼容性。

## v1.6.3 STB

扩展测试覆盖直链真实消息入口、慢响应、冷启动、短暂通信错误、换链后的新增字节、POST 跳转、小文件边界和排队写盘失败。引擎集成测试使用模拟浏览器事件和真实本地 API，验证两个相同下载只排一次队、只请求一次文件，逐字节核对结果。另验证 429 后重试、拒绝 Range 的单连接下载和手动回退限制。

在 Windows 上用含空格的文件名下载后点击「文件夹」，检查资源管理器前置、选中正确文件且稍后解除临时置顶。此项涉及交互式桌面，单独验证。

## v1.6.2 STB

- 断点换链校验覆盖无版本标识（同长度不同内容/同前缀）、弱 ETag、伪造强 ETag 但中段字节不一致、ETag 不一致及强 ETag / Last-Modified / SHA-256 正常匹配场景，并包含真实引擎端到端暂停→拒链→换链续传验证。
- HLS 回归覆盖 `#EXT-X-MAP` 的 `BYTERANGE`（显式与默认 `@0`）、重复相同初始化段、不同初始化段拒绝、`#EXT-X-DISCONTINUITY` 拒绝、加密初始化段缺 IV 拒绝及带显式 IV 的 AES-128 初始化段解密与 fMP4 容器校验。
- 双轨合流回归验证 FFmpeg 命令在 `.tmp` 输出后缀下显式携带 `-f mp4`，并在 FFmpeg 失败或输出空文件时回退至纯 Rust 合流器。

## v1.6.5-beta

- `ramp.rs` 单元测试验证首波保持单 `Range` 探测（规避 `503 Retry-After` 并发撞限）、确认 `206` 后二波多段直扩 `2 -> 8`（段起点严格递增）、2 秒短冷却、槽位释放即刻补位，以及同源 600s 并发缓存（上限 8，遇 `429`/`503` 清除）。
- `dns.rs` 单元测试验证多 IP 轮询分散且保留完整 IPv4 优先回退列表、故障 IP 120s 降权兜底、IPv6 延迟明显更优（>15 ms）时切换优先级、缓存失效清理，以及 `public_only` 拒绝回环地址。
- `types.rs` 单元测试验证多镜像 EWMA 吞吐加权调度、健康空闲镜像预热与 `swap_mirror` 切换。
- 引擎端到端测试新增双镜像联合分片（确认双源均承接 Range 分片并通过 SHA-256 校验）与尾部篡改镜像自动隔离回退验证。
