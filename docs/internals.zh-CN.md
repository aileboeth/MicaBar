# MicaBar 实现说明

## 数据来源

| 内容 | 来源 |
| --- | --- |
| 连接表 + PID | IP Helper `GetExtendedTcpTable` / `GetExtendedUdpTable` |
| 每程序网速 | ETW `Microsoft-Windows-Kernel-Network`（需要管理员） |
| 程序名 / 图标 | `QueryFullProcessImageNameW`、文件版本信息 FileDescription、`SHDefExtractIconW` |
| 域名 | mihomo 连接的 host / sniffHost；Windows DNS 缓存反查；ETW `Microsoft-Windows-DNS-Client` 事件 3008 的实时解析（TUN 下 DNS 缓存几乎是空的） |
| 国家 / ASN | 代理客户端自带的 `country.mmdb`（mihomo Meta-geoip0 或 MaxMind 格式）和 `ASN.mmdb`，或 exe 旁边的 `geo\` 目录 |
| 节点 / 规则 | mihomo 控制接口 `/connections`（命名管道 `\\.\pipe\MihomoParty\...` 或 external-controller） |
| 出口 IP | 代理：ipinfo.io → api.ipify.org → ifconfig.me；直连：4.ipw.cn → myip.ipip.net → ip.3322.net |
| IP 类型 / 归属 | `iporg.rs`：类型来自 proxycheck.io 的 type（Residential / Business / Hosting / Wireless，免 key 每天 100 次），外加 provider / organisation / hostname；ip-api.com（`lang=zh-CN`）给中文省份和 proxy 标记，它的 mobile 标记不用（国内整段固网都被标成 mobile）；国内运营商按 ASN / 名称在本地翻成中文；任一来源标代理就显示「被标代理」；按 IP 缓存 24 小时（`iporg-cache.json`，带版本号，失败的 10 分钟后重试） |

直连出口检测绑定物理网卡的地址发出（Windows 按源地址选网卡），域名先用 223.5.5.5 DoH / 119.29.29.29 解析，
所以 TUN 和分流规则（比如把「查 IP」网站送去代理的规则组）都影响不到它。

支持识别的代理客户端：Clash Party / Mihomo Party、Clash Verge、v2rayN、sing-box、xray 等（按进程名）。
节点和规则信息目前只有 mihomo 内核提供；出口控制只支持 Clash Party / Mihomo Party。

## 出口控制

| 范围 | mihomo 规则 | 层级 |
| --- | --- | --- |
| 仅本程序访问某域名 / IP | `AND,((PROCESS-NAME,x),(DOMAIN,y))` / `IP-CIDR` | 1 |
| 仅本程序访问某主域 | `AND,((PROCESS-NAME,x),(DOMAIN-SUFFIX,y))` | 2 |
| 某域名 / IP | `DOMAIN` / `IP-CIDR,…,no-resolve` | 3 |
| 某主域 `*.x.com` | `DOMAIN-SUFFIX` | 4 |
| 整个程序 | `PROCESS-NAME` | 5 |

层级小的先匹配。每个层级 × 目标（拦截 / 直连 / 代理）是一个 file 规则集 `micabar-<层级>-<目标>`，
文件在内核目录（mihomo 的 `-d`）下的 `micabar\`。「代理」= 覆写自带的 `MicaBar` 分组（`include-all`）。

启用流程：Clash Party 把覆写列表 `override.yaml` 缓存在内存里、之后会整份写回，所以运行中改文件会被冲掉。
启用时：备份 `override.yaml` 到 `%LOCALAPPDATA%\MicaBar\backup\` → 结束 Clash Party 和内核 → 写入全局
JS 覆写 `override\micabar.js` 并登记 → 用原来的权限重新打开 Clash Party（原来不是管理员时经 explorer.exe 降权）
→ 等内核报告规则集都已加载；超时则结束、还原、重启。之后每次点选只改 `micabar\*.yaml`，调用
`PUT /providers/rules/<名字>` 刷新，再 `DELETE /connections/<id>` 断开受影响的连接让程序重连。
规则本身存在 `%LOCALAPPDATA%\MicaBar\rules.json`。覆写内容和当前版本不一致时提示「更新」。

## 泄漏守卫

JS 覆写把 3 个守卫规则集（`micabar-guard-domain` / `-kw` / `-ip` → `MicaBar`）插在订阅里
**最后一条按目的地分到代理组的规则之后、下一条直连规则之前**（目标是 DIRECT，或默认选中 DIRECT 的分组；
NETWORK / DST-PORT / PROCESS 之类不按目的地分流的规则不算）。例如插在 `geolocation-!cn` 之后、
`cn_domain → 🇨🇳 国内服务` 之前，于是 Google、Netflix、AI 等按服务分好的组照旧，只有会落进直连的才被截住。

检测：经过 mihomo 且链路为 `DIRECT`（MicaBar 自己的规则除外）= 规则漏网；mihomo 在运行、目的地是公网、
连接却没经过它 = 绕过代理。同一程序 + 目的地 10 分钟内只通知一次；全屏时不弹通知。

禁止直连：`netsh advfirewall` 出站阻止规则，`program=` 该程序，`remoteip=` 公网地址段（不含回环、私网、链路本地、
CGNAT、组播），再用 `SetTcpEntry` 重置它现有的 IPv4 连接。TUN 模式下不提供（程序的流量也走虚拟网卡，会彻底断网）。

通知：未打包的 exe 要先在 `HKCU\Software\Classes\AppUserModelId\com.aile.micabar` 登记 DisplayName / IconUri。

## 窗口与交互

- 窗口是固定大小的透明置顶窗口；胶囊 / 面板由页面绘制，位置用可动画的 CSS 变量（`@property --ix/--iy`）。
- 后端每 15 ms 读光标位置，按页面报告的胶囊 / 面板矩形（物理像素）决定是否接收鼠标（`set_ignore_cursor_events`）。
  悬停要停留一段时间才展开；按着鼠标键时不展开；离开或在外面点击就收起；点击模式下由页面报告按下事件。
- 前台窗口铺满显示器 = 全屏（游戏）：点击穿透、磨砂截屏暂停；悬停是否展开看 `interaction.fullscreen`（open / pill / hide），光标被游戏隐藏时一律不展开。
- 页面的 devicePixelRatio 包含 Windows「文本大小」，窗口尺寸由页面按它计算。

## 磨砂玻璃

DXGI 桌面复制（本窗口用 `SetWindowCompositionAttribute(WCA_EXCLUDED_FROM_DDA)` 排除，截图仍然能看到它），
GPU 生成 mip 取 1/4 尺寸，CPU 三遍盒式模糊 + 轻微提高饱和度，原始字节通过 Tauri Channel 发给页面画到 canvas；
只在岛背后的区域有变化时出帧。着色随背景亮度调整。

## 发布

```powershell
.\tools\build-release.ps1 -Notes "更新说明"
# -> dist\release-<版本>\  MicaBar_<v>_x64-setup.exe (+ .sig)、MicaBar_<v>_portable.exe、latest.json、SHA256SUMS.txt
```

把这些文件上传到 Release `v<版本>`。应用内更新读 `releases/latest/download/latest.json`，校验签名后静默安装。
签名私钥 `keys\micabar.key` 不进仓库；公钥在 `src-tauri\tauri.conf.json`。

## 测试虚拟机

`tools\vm-test.ps1` 通过 SSH 操作一台 Windows 测试机（环境变量 `MICABAR_VM=user@host`，可选
`MICABAR_VM_KEY`）：复制程序、用计划任务 `/IT` 启动到已登录的桌面、截图 / 点击 / 拖动 / 按键 / 滚轮、
修改设置并重启、读日志。`tools\vm\fullscreen.ps1` 模拟全屏游戏窗口。

## 分组出口

JS 覆写给每个 select / url-test / fallback / load-balance 分组加一个 `listeners` 入站：`mixed`、只听 `127.0.0.1`、
端口 `47800 + 序号`、`proxy: <分组名>`（进来的流量跳过规则直接交给该分组）。MicaBar 从运行中的配置文件读出这些入站，
经各端口查出口 IP，并沿 `/proxies/<分组>` 的 `now` 一路找到实际节点。自动模式 = MATCH 规则的兜底分组 + 按连接流量
打分（半衰期约 23 分钟）最高的分组；新分组开始有流量时最多每分钟补测一次。

## AI 额度

| 工具 | 凭据 | 查询 |
| --- | --- | --- |
| Claude Code | `~/.claude/.credentials.json` 的 `claudeAiOauth.accessToken` | `GET api.anthropic.com/api/oauth/usage`（`anthropic-beta: oauth-2025-04-20`）：`five_hour` / `seven_day` 的 `utilization`、`resets_at` |
| Codex | `~/.codex/auth.json`（ChatGPT 登录） | `GET chatgpt.com/backend-api/wham/usage`；没有时读会话日志里最近的 `rate_limits`；自定义服务商（API）没有订阅额度 |
| Antigravity | 新版（2.3x，单个 hub 语言服务器，口令从 stdin 传入）：Antigravity 给本机客户端写的 `~/.gemini/antigravity/daemon/hub_<端口>.json`（pid、端口、`csrfToken`；只认 pid 还在运行的那个，旧文件会留着）；旧版：运行中的 `language_server` 命令行里的 `--csrf_token` | 本机端口 `…/LanguageServerService/RetrieveUserQuotaSummary` 或 `GetUserStatus`（自签名证书，只连回环） |
| Grok | `~/.grok/auth.json`（grok CLI 登录） | `GET cli-chat-proxy.grok.com/v1/billing?format=credits` |

凭据每次查询时读取，只发给该工具自己的服务，不保存、不写日志、不续期（过期时提示打开该工具用一下）。
「开着」的判断对每个工具一样（`aiwork.rs`，每 2 秒看一次进程）：有 CLI 进程，或桌面程序有可见窗口（只在托盘里不算）；最后一次看到后再保留 1 分钟。

正在跑的任务都只读各家自己的状态：Claude Code 读 `~/.claude/sessions/<pid>.json`（`status` = busy / waiting / idle，`procStart` 用来认进程，`promptedAt` 是开始时间）；Codex 读 `~/.codex/thread_history_<n>.sqlite` 里 `status = inProgress` 的轮次；Antigravity 读 `~/.gemini/antigravity(-cli)/conversation_summaries.db` 的运行状态（步骤状态 9 = 等用户）。取编号、状态、时间和工作目录；早于当前进程启动、或 1 小时没有新动作的视为崩溃残留。一轮结束后确认是真的跑完（没被 Esc 中断、没失败、进程还在）才发「任务完成」。

查询失败时保留上次的数字并标明时间。Antigravity 和 Grok 的接口是按公开的社区资料实现的，还没有在真机上验证过。

## 正在播放与桌面窗口

正在播放：`GlobalSystemMediaTransportControlsSessionManager`（MTA 线程每 1.5 秒轮询；换歌时才读封面）。
桌面窗口 `manager.html` 与岛共用 `app.js`（`body[data-mode=manager]`），在事件循环线程上创建：在命令线程里创建的
WebView 窗口只有收到鼠标输入后才重绘。两个窗口的 WebView2 启动参数必须一致（`additionalBrowserArgs`）。

## 动效与新手教程

`ui/motion.js` + `ui/motion.css` 是一层独立的动效：滚动计数器（`Odo`）、卡片跟随指针倾斜和光斑（`.tilt`）、
按压 0.96 + 内阴影、松手超调回弹（`.pressing` / `.pop`）、底部抽屉（`Sheet`：橡皮筋、按松手速度选锚点、
阻尼弹簧）、卡片放大成页面（`sharedZoom`）、列表依次弹入（`Cascade`）。页面每秒按 HTML 字符串重建一次，
所以这些状态都存在 DOM 之外，重建后由 `afterRender()` 放回新元素（倾斜角、计数器上一次的数字、入场动画进度用负的
`animation-delay` 接上）。弹簧曲线是采样好的 CSS `linear()`（`--ease-fluid` 高阻尼、`--ease-bounce` 约 15% 超调）。
`html.no-anim` 关掉全部动效：`appearance.motion` = auto（跟随 Windows「动画效果」）/ on / off。

网速图（`Charts.line` 的 `scrub` / `area` / `slide`）：单调三次曲线（不会画出数据里没有的峰谷），渐变填充按
序列的 90 分位定位（避免一个尖峰把填充拉淡），十字线用弹簧滑到最近的采样点，上方的大数字通过 `onScrub` 跟着变；
新采样到达时整段曲线向左平移一格而不是跳一下。

新手教程（`general.tourDone`）：收起时教程卡片代替胶囊（后端 `ws.tour` 让它像通知卡片一样接收点击、不触发展开），
展开后卡片在面板底部，脉冲描边指向当前讲的东西；教程进行时后端不会因为鼠标离开 / 点外面而收起面板。
设置 → 关于「重新看教程」经 `tour_restart` 通知岛重新开始。

## 实时活动：AI 任务、断网诊断、新程序联网

胶囊最前面的「实时活动」不参与折叠（折叠从末尾开始），展开后在顶栏 `#pg-live` 再显示一份可点的（悬停展开模式下
收起的胶囊是点击穿透的，点不到）。它们每秒随计时重建，循环动画用按时钟算的负 `animation-delay`（`livePhase()`）接上，
入场动画只在出现后的 0.5 秒里加（`liveEnter()`）。

**AI 任务**：Claude Code、Codex、Antigravity 由 `aiwork.rs` 每 2 秒读一次状态，交给 `agents::sync_watched`。
Antigravity 的摘要表写得慢：新对话的第一轮，时间一栏可能几分钟都是 0001 年，所以是否还在写、何时开始看对话自己的
`conversations/<id>.db`（和非空的 `-wal`）的文件时间；`agy -p` 这类一次性任务中途等后台命令时会变成 IDLE + `not_fully_idle`，
仍算在干活。几个工具一起干活时，胶囊里每个工具的图标都显示。`agents.rs` 里
按钩子 + transcript 跟踪的那套只给 Grok 用（自己的钩子文件；它也会执行 Claude Code 的钩子，字段是 `sessionId`，据此区分）；
本机状态已经能读到的会话，钩子调用直接忽略，不会重复。以前版本写进 Claude Code / Codex 配置的钩子，启动时由
`notify::drop_old_hooks` 移除（只动自己那几条，先备份一次）：MicaBar 没开或回得慢（`curl -m 2`）时，它们会在
Claude Code 里显示「Stop hook failed」。

**断网诊断**（`netdiag.rs`）：后台直连探测 = 119.29.29.29 / 223.5.5.5 的 HTTP 解析接口（纯 IP，绕开 DNS；要求返回 HTTP
状态行，TUN 下内核先握手也骗不过），经代理探测 = 本地端口发 `generate_204`；系统代理指向本机端口但没人监听也算失败；这两种都不经过系统 DNS，
所以另有 DNS 探测（每 30 秒 `DnsQuery` 绕过缓存解析 www.baidu.com / www.qq.com）。
连续两次失败 → 完整诊断：网卡（非 TUN、有 IPv4 网关）→ ping 网关（不回 ping 只记警告）→ `DnsQuery` 绕过缓存 →
直连 → 代理端口 → 经代理请求，第一个断开的环节给结论和修复按钮。问题显示期间每 5 秒探测，连续两轮正常再完整
确认一次才算恢复。系统代理守护：代理软件运行且系统代理曾指向它的端口，之后被关掉 / 改掉超过 6 秒 → 提醒，
「恢复」写回注册表并 `InternetSetOption` 通知；「是我关的」在它再次指向代理之前不再提醒。

**新程序联网**（`firstnet.rs`，`%LOCALAPPDATA%\MicaBar\known-apps.json`）：按路径识别，含「数字.数字」的目录段折叠成
`*`（`app-1.0.9175`、`125.0.6422.60`），程序更新不算新程序。第一次运行用流量历史里的程序做种子，再静默学习 10 分钟。
默认跳过 `%SystemRoot%` 下的系统程序。阻止 = 防火墙规则 `MicaBar 禁止联网 - <exe>`（全部出站；回环不受防火墙
管，所以出口控制开着时另加一条按进程名的 REJECT 规则拦住它走系统代理的流量），并断开它现有的公网连接。
通知卡片带按钮（`Note.actions`），有按钮的通知总是以卡片弹出、停留至少 15 秒；操作结果写在卡片上
（胶囊上的闪现会被卡片挡住）。防火墙在某个网络配置下是关着的（注册表 `EnableFirewall`，组策略优先）时，
规则照加，但「阻止联网」/「禁止直连」都明确提示规则暂不生效。断开已有连接用 `SetTcpEntry`（DELETE_TCB）：
连接从系统表里消失、不再有数据，程序自己要等到超时才发现。

代理软件的 exe 路径存在 `%LOCALAPPDATA%\MicaBar\proxy-client.txt`（只认文件名就是客户端名的那个进程），
MicaBar 重启后代理软件已经退出，诊断也能给「打开 Clash Party」。名字带 setup / install / update / uninst 的程序
和 clash-party-* / mihomo-party-* 辅助程序不算内核（Clash Party 自动更新时的安装包曾被当成内核）。

虚拟机测试：`tools\vm\ltest.ps1`（假 Claude 钩子、伪新程序、关系统代理、坏 DNS、临时开防火墙带 4 分钟自动关闭）。

## 界面语言

- 代码里写的中文就是翻译的键（gettext 式）。界面用 `tr("{0} 个 IP", n)` / `trc("pill", "连接")`（同一个词在不同地方意思不同时加场景前缀，没有对应条目就退回不带前缀的键），
  后端用 `crate::tr!("{0} 换到了 {1}", group, node)` / `crate::i18n::t("…")`；占位符一律是 `{0} {1}…`。
- 译文在 `ui/i18n/<lang>.js`（`I18N.add("en", {...})`），简体中文不需要文件。界面只加载当前语言那一个（`ui/i18n.js` 在解析时 `document.write` 出脚本标签）；
  后端用 `include_str!` 把同一批文件编译进去，所以岛、桌面窗口和后端生成的文字（诊断结论、通知、报错、托盘菜单）永远是同一套译文。
- 语言由后端决定：设置 `general.lang`（`auto` = `GetUserDefaultUILanguage` 映射到 10 种之一，其余语言用英文）。界面启动时用 localStorage 里缓存的语言，
  拿到 `ui_lang` 后不一致就写回缓存并刷新窗口；改设置时后端换字典、重建托盘菜单、重新检测出口（IP 归属的地区名和运营商跟着语言走，缓存按语言区分）。
- 不翻译的中文：写进代理软件覆写 / 规则文件的名字和注释、防火墙规则名（`MicaBar 禁止联网 - …`，之后要靠名字找回规则）、解析 Telegram 中文界面的关键词、用户输入前缀（`排除:` `关键词:`）。
  后端靠自己报错文字做判断的地方改成了标记前缀：`absent:`、`soon:`（AI 额度一分钟后重查）、`warn:`（新程序联网卡片的警告样式），显示前去掉。
- 加新文案后：运行 `node tools/i18n-check.mjs`，它列出每个语言文件缺的键、`{N}` 对不上的条目和不再使用的条目；把缺的译文补进 `ui/i18n/<lang>.js`（繁体中文可以由简体转换后再改台湾用语）。
