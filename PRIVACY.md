# 隐私政策 · Privacy Policy

更新日期：2026-12-31 · Last updated: 2026-12-31

[中文](#中文) · [English](#english)

---

## 中文

### 简单说

Zephyr 没有账号，不收集使用统计，也没有自己的服务器。你的配置、订阅、规则、日志和设置保存在你自己的电脑上。

### Zephyr 自己会连接哪些地址

下面列出 Zephyr 应用本身会发出的网络请求（已对照源代码核对）。Zephyr 不会主动附加账号、设备编号或使用记录；请求可能发送你在自定义网址中填写的查询参数或凭据；网址的片段部分（# 后面的内容）不会包含在 HTTP 请求中。

| 连接到 | 什么时候 | 发送了什么 | 用来做什么 |
|---|---|---|---|
| `api.github.com`（MetaCubeX/mihomo 的发布信息）和 `github.com/MetaCubeX/mihomo/releases.atom`（版本检查时两者同时请求，用先回来的那个；补取校验值只请求 API） | 打开「自动检查内核更新」后每次启动时（默认关闭），你手动检查内核更新时，更新内核需要补取校验值时，或更新 Zephyr 时需要自动选择安装包类型时 | 普通的网页请求。先直接连接，连不上再经过 Zephyr 自己的内核连接 | 查看内核有没有新版本、选择安装包类型，或取得 SHA256 校验值以验证下载的内核 |
| `github.com/MetaCubeX/mihomo/releases/download/…`、`objects.githubusercontent.com`、`release-assets.githubusercontent.com` | 你选择更新内核时 | 同上 | 下载内核 |
| `api.github.com`（Juwan-Hwang/Zephyr 的发布信息） | 打开「自动检查应用更新」后每次启动时（默认关闭），你手动检查更新时，或选择更新 Zephyr、下载安装包之前 | 同上 | 查看 Zephyr 有没有新版本，取得安装包信息及用于完整性验证的校验值 |
| `github.com/Juwan-Hwang/Zephyr/releases/download/…`、`objects.githubusercontent.com`、`release-assets.githubusercontent.com` | 你选择更新 Zephyr 时 | 同上 | 下载新版本 |
| `github.com/MetaCubeX/meta-rules-dat/releases/…`、`objects.githubusercontent.com`、`release-assets.githubusercontent.com` | 你在「Geo 数据库」点「立即更新」时 | 同上 | 下载 GeoIP / GeoSite 数据和校验值 |
| `api.github.com`（clash-verge-rev、mihomo-party、FlClash 三个项目的发布信息） | 「启用订阅客户端伪装」打开时（默认打开），应用启动后读取一次；启动后再打开该选项时，如本次会话尚未成功读取版本，会立即发起读取；在单个订阅里选用其中一个客户端并保存时也会读取 | 同上 | 取得这些客户端的最新版本号，下载订阅时填进 User-Agent |
| `gist.githubusercontent.com`（Zephyr 维护者的 gist 里的 `notices.json` 和签名 `notices.json.minisig`） | 「数据与安全」里「接收官方通知」打开时（默认打开）：启动约 15 秒后一次（轻量模式下关窗后重新打开窗口也算一次启动），之后每 4 小时一次；重新打开时立即一次；关闭后不再请求 | 普通的网页请求，只带包含应用版本号的 User-Agent（`Zephyr/<版本号>`），不发送设备标识或使用数据。先直接连接，连不上再经过 Zephyr 自己的内核连接。GitHub 能看到你的 IP 地址（或经内核时节点的地址） | 取得 Zephyr 项目发布的官方通知（例如安全提醒），验证签名后只在本机判断是否适用于你的版本、系统和安装方式 |
| `www.gstatic.com/generate_204`（默认，可在设置里改成别的地址，例如 `cp.cloudflare.com`、`captive.apple.com`、`connect.rom.miui.com`） | 测试节点延迟时：你点测试，控制台首页自动测当前节点，或同时打开「节点评分」和「定时测速」后（默认关闭）定期测试所有节点 | 经由被测节点发出，对方看到的是节点的地址；被测的是 DIRECT（直连）时不经过代理，对方看到的是你自己的公网地址 | 测量节点延迟 |
| `cachefly.cachefly.net`（默认），或 `speed.cloudflare.com`、你自己填的地址 | 只有你开始测速时 | 经由被测节点发出，对方看到的是节点的地址 | 测下载速度 |
| `ip-info.com/json`；查不到时依次改用 `speed.cloudflare.com/meta`（Cloudflare 测速页的元数据接口，不做下载测速）和 `www.cloudflare.com/cdn-cgi/trace` | 只有打开「显示 IP 地址」后（默认关闭）：启动时、换节点后、配置重新加载后、你点「重新查询」时按需查询；同一次运行配置中，切回已查询的节点并确认节点未被替换后，可以复用内存结果，快速切换也可能在请求发出前取消查询；ip-info.com 查不到时立即改用 Cloudflare；元数据接口查到时再请求一次 trace，补上只有 trace 才给的 WARP / Gateway 状态（它看到的出口地址不同时不采用）；三者都没查到、且 ip-info.com 像是暂时不可用（连不上或返回 503/504）时，整轮在 1、2、4 秒后最多再试 3 次，一次查询最长 30 秒；某次没查到时，30 秒后再试一次 | 经由当前节点发出，对方看到的是节点的出口地址；若节点与你共用同一公网出口（例如同一路由器下的自建节点），这就是你自己的公网地址；无法这样查询的节点（例如 DIRECT）不会查询。请求还会发送包含应用版本号的 User-Agent（`Zephyr/<版本号>`）。结果只留在内存里，不写入磁盘或日志 | 显示网站看到的 IP 地址、大致位置和运营商；改用 Cloudflare 时还有出口所连的 Cloudflare 机房及是否经由 WARP / Gateway。数据由 ip-info.com（Shifter）提供，见其[隐私政策](https://ip-info.com/privacy)；改用 Cloudflare 时由 Cloudflare 提供 |
| DNS 服务器：`doh.pub`、`dns.alidns.com`，备用 `dns.cloudflare.com`、`dns.google`；用来找到它们的 `223.5.5.5`、`119.29.29.29`、`1.1.1.1`、`8.8.8.8` | 「DNS 防泄漏」打开时（默认打开），由代理内核在需要解析域名时连接。服务器可以在设置里改 | 要解析的域名 | 解析域名，避免 DNS 绕过代理 |

### sing-box 和 Xray 扩展

手动检查扩展版本时，Zephyr 请求 `github.com/SagerNet/sing-box/releases/latest` 或 `github.com/XTLS/Xray-core/releases/latest`，从重定向地址读取版本。更新时还会请求 `api.github.com/repos/…/releases/latest` 获取发布信息和下载包校验值。这些请求不经过下载镜像。

安装、预览时补装或更新扩展会从对应项目的 `github.com/…/releases/download/…` 下载文件，可能重定向到 `objects.githubusercontent.com` 或 `release-assets.githubusercontent.com`。如设置了 HTTPS 内核镜像，Zephyr 会把完整的上游下载地址发给镜像。下载服务器能看到请求的版本、平台和出口 IP 地址。上述检查和下载请求的 User-Agent 包含应用版本号（`Zephyr/<版本号>`），不发送你的代理配置或订阅内容。

### 你自己添加的地址

你添加的订阅链接、远程规则或脚本地址，以及订阅里的节点，Zephyr 会按你的设置去连接（例如下载、更新订阅）。这些服务由你选择，它们怎样处理数据，以各自的隐私政策为准。

订阅的自动模式在生效内核为 sing-box 或开启按需联邦的 mihomo 时，首答有效后可能向同一订阅地址再发一次请求，使用包含 sing-box 版本的 SFM User-Agent（未安装时用清单版本）。按需联邦默认开启。选择仅主请求可禁用第二次请求。

### 代理内核

Zephyr 默认使用 Mihomo，也可按配置运行 sing-box 或 Xray。Mihomo 可按需启动 sing-box 辅助进程。内核替你电脑上的程序连接它们要访问的网站：按你的配置经节点转发，或在直连（DIRECT）模式和直连规则下直接连接。除此之外，内核只连接配置里的地址（你的节点、DNS 服务器和规则集地址），以及上表里 Zephyr 交给内核发出的延迟测试、测速和 IP 查询地址。直接发送的 GitHub 更新请求遇到连接、DNS、TLS 或超时错误，返回 5xx 或与网络路径有关的状态码（403、407、408、429、451），或者响应内容在传输中途失败时，若应用管理的内核可用，更新器也会通过内核重试。测试直连（DIRECT）的延迟时，请求由内核直接发出；出口 IP 查询只针对可用的代理节点，不查询 DIRECT。下载测速也可能沿服务器返回的重定向连接其他 HTTP 或 HTTPS 主机；这些目的地同样会看到所选节点的出口地址。除此之外，Zephyr 不会额外让内核连接其他地方。

### 打开外部网页

在「关于」里点 GitHub 主页、隐私政策或更新说明里的链接，会用你的默认浏览器打开这些网页。

### 联系我们

有疑问请到 [项目主页](https://github.com/Juwan-Hwang/Zephyr) 联系；安全漏洞请按 [SECURITY.md](SECURITY.md) 的方式私下报告。

这份政策有变化时，会更新本页和上面的日期。

---

## English

### In short

Zephyr has no account, does not collect usage statistics, and has no server of its own. Your profiles, subscriptions, rules, logs and settings are stored on your own computer.

### What Zephyr itself connects to

Below are the network requests the Zephyr app itself makes (checked against the source code). Zephyr does not add account details, device IDs or usage history. Requests may transmit query parameters or credentials you put in custom URLs. URL fragments (the part after #) are not included in HTTP requests.

| Connects to | When | What is sent | Why |
|---|---|---|---|
| `api.github.com` (MetaCubeX/mihomo releases) and `github.com/MetaCubeX/mihomo/releases.atom` (version checks request both at once and use the first answer; missing digests use only the API) | On every start when "Check for core updates" is on (off by default), when you check for core updates, when a core update needs a missing digest, or when a Zephyr update needs to choose an installer variant automatically | An ordinary web request. Sent directly first, then through Zephyr's own core if the direct route fails | Check for a newer core, choose an installer variant, or obtain the SHA256 digest to verify the downloaded core |
| `github.com/MetaCubeX/mihomo/releases/download/…`, `objects.githubusercontent.com`, `release-assets.githubusercontent.com` | When you choose to update the core | Same as above | Download the core |
| `api.github.com` (Juwan-Hwang/Zephyr releases) | On every start when "Check for app updates" is on (off by default), when you check for updates, or before downloading the installer when you choose to update Zephyr | Same as above | Check for a newer Zephyr and obtain installer details and the digest used for integrity verification |
| `github.com/Juwan-Hwang/Zephyr/releases/download/…`, `objects.githubusercontent.com`, `release-assets.githubusercontent.com` | When you choose to update Zephyr | Same as above | Download the new version |
| `github.com/MetaCubeX/meta-rules-dat/releases/…`, `objects.githubusercontent.com`, `release-assets.githubusercontent.com` | When you click "Update Now" under "Geo Databases" | Same as above | Download the GeoIP / GeoSite data and checksums |
| `api.github.com` (clash-verge-rev, mihomo-party and FlClash releases) | Once after start while "Subscription Fake Client" is on (on by default); enabling it after startup starts a lookup immediately if versions have not already been fetched successfully in that session; also when you pick one of those clients for a single subscription and save | Same as above | Get those clients' latest version numbers for the User-Agent used when downloading subscriptions |
| `gist.githubusercontent.com` (`notices.json` and its signature `notices.json.minisig` in the Zephyr maintainer's gist) | While "Receive official notices" under Data & Security is on (on by default): about 15 seconds after start (in Lightweight Mode, reopening the window after closing it counts as a start), then every 4 hours, and once right away when it is turned back on; nothing is requested once it is off | An ordinary web request carrying only a User-Agent with the app version (`Zephyr/<version>`); no device ID or usage data is sent. Sent directly first, then through Zephyr's own core if the direct route fails. GitHub sees your IP address (or the node's address when routed through the core) | Get official notices from the Zephyr project (for example security reminders); after the signature is verified, whether a notice applies to your version, system and install type is decided on your computer only |
| `www.gstatic.com/generate_204` (default; you can change it in Settings, e.g. to `cp.cloudflare.com`, `captive.apple.com` or `connect.rom.miui.com`) | When a node's latency is tested: when you test, when the console home tests the current node, or, with both "Node Scoring" and "Scheduled Speed Test" on (off by default), every node at regular intervals | Sent through the node being tested, so the site sees the node's address; when DIRECT is tested, the request does not go through a proxy and the site sees your own public address | Measure latency |
| `cachefly.cachefly.net` (default), or `speed.cloudflare.com` or an address you enter | Only when you start a speed test | Sent through the node being tested, so the site sees the node's address | Measure download speed |
| `ip-info.com/json`; if that fails, `speed.cloudflare.com/meta` (the metadata endpoint of Cloudflare's speed test page; no download test is run), then `www.cloudflare.com/cdn-cgi/trace` | Only when "Show IP Address" is on (off by default): once at start, after a node switch or configuration reload, and when you click "Look up again", as needed; switching back within the same runtime configuration may reuse a successful in-memory result after confirming it still represents the same node, and rapid switches may cancel a lookup before it is sent; if ip-info.com fails, Cloudflare is tried at once; when the metadata endpoint answers, the trace is also requested for the WARP / Gateway status only it gives (ignored if it sees a different exit address); only when all three fail and ip-info.com could not be reached or answered 503/504 is the whole round retried, up to 3 times after 1, 2 and 4 seconds, and one lookup takes at most 30 seconds; a lookup that finds nothing is tried once more 30 seconds later | Sent through the node in use, so the site sees that node's exit address; if the node shares your public network (for example a self-hosted node behind the same router), that is your own public address; a node that cannot be reached this way (for example DIRECT) is not looked up. Requests also send a User-Agent containing the app version (`Zephyr/<version>`). The result stays in memory only and is never written to disk or logs | Show the IP address sites see, its approximate location and network; when Cloudflare answers, also the Cloudflare data center the exit reached and whether it goes through WARP / Gateway. Data provided by ip-info.com (Shifter); see their [privacy policy](https://ip-info.com/privacy); by Cloudflare when Cloudflare answers |
| DNS servers: `doh.pub`, `dns.alidns.com`, fallback `dns.cloudflare.com`, `dns.google`; and `223.5.5.5`, `119.29.29.29`, `1.1.1.1`, `8.8.8.8` to reach them | While "DNS Leak Protection" is on (on by default), by the proxy core when it needs to resolve a name. You can change the servers in Settings | The domain names being resolved | Resolve names so DNS does not bypass the proxy |

### sing-box and Xray extensions

When you manually check an extension version, Zephyr reads the redirect target from `github.com/SagerNet/sing-box/releases/latest` or `github.com/XTLS/Xray-core/releases/latest`. Updates also request release metadata and the archive digest from `api.github.com/repos/…/releases/latest`. These requests do not use the download mirror.

Installing an extension, previewing a profile with a missing extension or updating an extension can download an archive from the project's `github.com/…/releases/download/…` URL. GitHub may redirect to `objects.githubusercontent.com` or `release-assets.githubusercontent.com`. If you configure an HTTPS kernel mirror, Zephyr sends it the full upstream download URL. The download server can see the requested version, platform and exit IP address. Both checks and downloads send the app version in the User-Agent (`Zephyr/<version>`), but not your proxy configuration or subscription contents.

### Addresses you add

Subscription links, remote rule or script addresses and the nodes in your subscriptions are contacted because you set them up (for example to download or refresh a subscription). Those services are your choice, and their own privacy policies apply.

Automatic mode may request the same subscription a second time after a valid first response when the effective kernel is sing-box or Mihomo with node federation (on by default). The SFM User-Agent includes the installed sing-box version or the manifest version if absent. Choose the primary request only to prevent a second request.

### The proxy core

Zephyr uses Mihomo by default and can run sing-box or Xray depending on your configuration. Mihomo can also start sing-box as an on-demand helper. The core connects to the sites the programs on your computer ask for: through your nodes as your configuration says, or directly in DIRECT mode and for direct rules. Beyond that, it only connects to addresses in your configuration (your nodes, the DNS servers and the rule sets) and to the latency-test, speed-test and IP-lookup addresses in the table above, which Zephyr sends through the core. When a direct GitHub update request encounters a connection, DNS, TLS or timeout failure, returns a 5xx or a route-dependent status (403, 407, 408, 429 or 451), or its response body fails partway through, the updater also retries through the managed core if it is available. Latency requests for DIRECT are sent directly by the core; exit-IP lookups only target usable proxy nodes and do not query DIRECT. Download speed tests may also follow server redirects to other HTTP or HTTPS hosts, which likewise see the selected node's exit address. Apart from these requests, Zephyr does not make the core connect anywhere else.

### Opening web pages

Links in About (GitHub homepage, this privacy policy, release notes) open in your default browser.

### Contact

Questions: see the [project page](https://github.com/Juwan-Hwang/Zephyr). Security vulnerabilities: please report them privately as described in [SECURITY.md](SECURITY.md).

When this policy changes, this page and the date above are updated.
