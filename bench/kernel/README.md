# 内核回环测试

在仓库根目录用 Python 3.11 或更高版本执行。普通 CI 只跑本地接收端自测。接收端不转发流量，不解析域名。测试会故意向直连收集端发一次请求，确认监测器能发现错误路径。

```sh
python3 -B -m unittest discover -s bench/kernel
```

Linux CI 先下载并核对固定构建，设置 `ZEPHYR_RELEASE_DIR`，再以普通用户通过 `bash bench/kernel/isolated.sh` 运行实核测试。新网络命名空间仅启用 lo，无外网路由。以下模式均不替换证书目录，降权后再执行测试：

- `--install` 接收安装库测试程序及其参数，不需要已解包的扩展或渲染器。
- `--traffic "$(command -v python3)" -B -m unittest discover -v -s bench/kernel` 另需 `ZEPHYR_SINGBOX_DIR` 和 `ZEPHYR_RENDER_FIXTURE`。
- `--xvfb` 接收桌面测试程序，另需独立的 `XDG_DATA_HOME`、`XDG_CONFIG_HOME`、`XDG_CACHE_HOME`，每个 Tauri 用例单独启动。比较探测所需的 192.0.2.1 路由只指向该空间的 lo。

`bash bench/kernel/switch_cases.sh "$TEST_BINARY"` 自动创建并回收每个用例的独立 XDG 目录，经 `--xvfb` 逐一运行 29 项桌面交接，包括真实主窗 IPC 停核、退出并重开后显式启动，随包和受管两种交接各五个中断边界，以及随包稳定晋升后发布中断和草稿冲突。每次必须恰好通过一项，未匹配或跳过不计成功。带计时驱动的 `measured_activation` 另按下文运行。

崩溃回退和撤销前，固定版本 Xray 的 `blackhole` 可能在写出 GET 的 503 前关闭。拒绝路径改用带首段载荷的 CONNECT，必须先读到完整的 `HTTP/1.1 200 Connection established` 和空行，随后无数据正常关闭。未确认就断开、返回载荷、重置或超时均失败。仅换目标端口发放行对照，必须在指定接收端读到首段并原路应答；全程及随后 150 ms 禁止端口不得收到连接。保留放行 GET 的 204 及 mihomo、sing-box 拒绝 GET 的 502 校验。

## Linux 桌面进程树空闲采样

在被测 GUI 进程树以外执行 `python3 -B bench/kernel/idle_tree.py PID`，指定桌面主进程，输出 JSONL 到仓库外。对 Zephyr、基线和可比 GUI 使用相同硬件、系统、核心构建、网络、节点、日志级别和窗口状态。等待 60 秒后每秒采集一次，共 300 秒。逐次累加树内进程 PSS 和 RSS，再报告 p50、p95 和采样峰值；CPU 按各成员用户与系统时间之和的增量计算，100% 表示一个核。成员按 PID 和启动 tick 固定，成员变化、数据缺失或采样延迟超限则整轮无效。独立服务、两次采样之间的短命进程不在此口径内，需另行记录，不得将不完整的树用于判胜。此工具不提供性能放行结论。

### 连续两批空闲预算

在专用 Linux 性能机同一次开机内，依次独立运行上次通过的 Zephyr、候选、基线、候选，每次退出后再启动下一个。四次均用同一份非空场景清单，记录硬件、系统、内核构建、网络模式、节点样本摘要、缓存、日志和窗口状态。不要写入订阅内容或凭据。传入与热负载相同的回环入口 `PROXY`，采样前后核对进程树内监听者与套接字，记录清单、根进程和监听者可执行文件的 SHA-256、会话摘要及计时频率。外部服务或不完整的进程树不能用作对照。

```sh
# 每次启动后分别令 NAME 为 base1、new1、base2、new2
python3 -B bench/kernel/idle_tree.py "$PID" --proxy "$PROXY" --scenario "$SCENARIO" > "$LOG_DIR/$NAME.jsonl"
python3 -B bench/kernel/idle_compare.py "$LOG_DIR"/{base1,new1,base2,new2}.jsonl
```

工具复算每个窗口的原始计数，拒绝重复窗口、环境或构建不符、缺样和汇总冲突。以进程树 PSS p95 为内存口径，增长须同时不超过 5% 和 10 MiB；CPU 增幅不超过单核 0.2 个百分点。两批均达标返回 0，连续两批超限返回 1，只有一批超限或证据不完整返回 2。该检查不证明清单内容与现场一致，不替代吞吐、延迟、冷启动、连续性或 B16 闸门。其他 GUI 仅在同任务同条件下单列实测，不能替代 Zephyr 基线。

## Linux 单核热负载

在隔离测试网络中，给每个被测 GUI 或裸核配置同一个仅监听 `127.0.0.1` 的 SOCKS5 入口 `PROXY`，规则将 `127.0.0.1/32` 的 TCP 请求交给唯一的 SOCKS5 节点 `127.0.0.1:NODE`，禁用节点探测、复用、TUN 和代理绕过。`NODE` 为预留空闲端口，接收器由脚本临时创建，永不转发。不能以同一条件配置的 GUI 标为未测。沿用空闲基准的场景清单和进程树根 PID，在应用预热后运行：

```sh
python3 -B bench/kernel/traffic.py "$PID" --proxy "$PROXY" --node "$NODE" --scenario "$SCENARIO" > "$LOG_DIR/$NAME-load.jsonl"
```

每轮测 30 次独立建连至 HTTP 首答完成，以及一条已建立连接上 128 MiB 完整数据校验的吞吐。默认 30 轮；少于 30 轮退出 2。失败退出 1，不生成成功汇总。仅接受进程树内同一 IPv4 回环监听者；进程树、构建或场景改变，意外直连、缺少接收记录或响应不符均无效。每轮前后采集进程树 CPU、RSS 和 PSS，峰值是采样峰值，不等同于进程生命周期最高值。该项不测冷启动、交接和独立系统服务。不得将裸核或冒烟结果视作 GUI 性能结论。

在同一性能机同一次开机内，按基线、候选、基线、候选顺序分别执行。用 `python3 -B bench/kernel/traffic_compare.py "$LOG_DIR"/{base1,new1,base2,new2}-load.jsonl` 复算。要求场景、监听者构建、负载和轮数一致，窗口不重叠。每批比较全部独立请求的 p95（增量 ≤0.3 ms），以及等字节量除以总传输时间的吞吐（下降 ≤3%）。均通过退出 0；一批超限或证据无效退出 2；连续两批超限退出 1。此结论仅覆盖热负载，不替代空闲、冷启动和安全验收。

## Linux 进程冷启动

使用与热负载相同的入口、节点和场景设置。只在隔离测试机及一次性用户目录执行，关闭系统代理、TUN、其他实例和独立服务。命令必须直接启动被测主程序，不能经启动器转交已有实例。每轮测量后脚本终止自己创建的进程，超时强制停止并判失败；测试机负责隔离和清理子进程，不能用于日常配置。

```sh
python3 -B bench/kernel/cold.py --proxy "$PROXY" --node "$NODE" --scenario "$SCENARIO" -- "$APP" > "$LOG_DIR/$NAME-cold.jsonl"
```

从创建进程前的 `start_ns` 至收到第一个正确出口完整应答的 `first_ns`，限时 10 秒，记录尝试次数。首次成功后核对新进程树、入口所属进程及构建摘要，拒绝旧监听、意外直连和错误路由。`usage` 是首答后单次采样，不是启动峰值。每轮新进程，页缓存可能已热。默认 30 轮；不足退出 2，失败记录轮次和错误类别并退出 1。无法直接启动或核对归属的 GUI 不纳入对照。

在同一次开机内按基线、候选、基线、候选顺序测量，用 `python3 -B bench/kernel/cold_compare.py "$LOG_DIR"/{base1,new1,base2,new2}-cold.jsonl` 复算。四个窗口不重叠，各至少 30 轮、轮数相同、场景与内核一致。按每轮首答耗时的最近秩计算 p50 和 p95，另列首答后进程树采样的 CPU 时间总和和最大 RSS、PSS。两批 p95 增幅均 ≤5% 退出 0，均超限退出 1，一批超限或记录无效（包括启动失败）退出 2。该项不覆盖交接或故障恢复。

## Linux 单核合并复算

在独占性能机上先完成第一批空闲、热负载和冷启动的基线与候选，再重复一整批。每项均用上述命令，`NAME` 依次取 `base1`、`new1`、`base2`、`new2`，保留全部 12 份原始记录。各窗口不得并行。传入采样使用的两个 GUI 可执行文件、同一个监听内核可执行文件和场景清单：

```sh
python3 -B bench/kernel/single_report.py "$LOG_DIR" --baseline "$BASE_APP" --candidate "$APP" --kernel "$KERNEL" --scenario "$SCENARIO"
```

按原始计数重新计算各项，核对文件摘要、开机会话、计时频率、批次顺序与采样区间。任一指标超限即该批超限，连续两批超限退出 1；仅一批超限需复测，或证据不完整、错配，退出 2。两批均达标退出 0。该结果只覆盖单核三项预算，不验证现场清单、机器独占、切换连续性或联邦默认条件。裸核不充当 GUI，其他客户端需另列版本和同任务实测，未测不排名。

## Linux 同任务 GUI 对照

在独占机同一次开机内串行采集。每项共用同一份场景清单，记录硬件、系统、端口模式、内核、节点集、网络、日志、缓存与窗口状态。使用实际发布 GUI 的进程树，不能用桌面测试后端、裸核、启动器或树外服务代替。分别保存每个产品的原始记录；无法同条件完成的任务标为未测，在报告旁列出原因。每个任务单独复算，例如：

```sh
python3 -B bench/kernel/gui_report.py warm --scenario "$SCENARIO" --kernel "$KERNEL" \
  --app zephyr "$VERSION" "$APP" "$LOG_DIR/zephyr-load.jsonl" \
  --app clash-verge-rev "$PEER_VERSION" "$PEER" "$LOG_DIR/verge-load.jsonl"
```

`--app` 可重复，依次为产品、数字版本（可带 v）、GUI 可执行文件、样本。其余产品标识为 `mihomo-party`、`v2rayn`、`gui-for-cores`、`hiddify`。`idle`、`warm`、`cold` 各读上述单份 JSONL。`handoff` 读仅含按时间补零排序的逐轮 JSON 目录，`--kernel` 是旧核，另传 `--new-kernel`，同核重载时两者相同。

核对宿主和监听者摘要、场景、开机会话、计时频率、轮数及非重叠窗口。逐项列出实测、未测和最优对照（并列全列）；差值为 Zephyr 减最优对照，仅吞吐越大越好。交接失败保留统计，不排名，退出 1。原始数据无效、不可比或没有对照退出 2。退出 0 仅表示本项可比较，不证明领先，也不验证产品标签、环境独占或替代两批回归和联邦闸门。

## Linux 桌面交接

沿用热负载的隔离条件。准备两个只在 SOCKS5 节点端口不同的配置 A、B，分别指向 `OLD`、`NEW`。桌面程序已运行 A，交接前后使用同一回环入口。为每个被测 GUI 提供本地可信的自动化程序（绝对路径），须支持两个参数值：`prepare` 只准备并等候预览，`apply` 提交并等待应用确认，各限 10 秒。无独立预览时 `prepare` 不做操作并在场景清单中标明，不能将其当作无损准备的证据。驱动不得读取测量结果或代替应用收发流量。

```sh
python3 -B bench/kernel/handoff.py "$PID" --proxy "$PROXY" --old "$OLD" --new "$NEW" --scenario "$SCENARIO" --driver "$DRIVER" > "$LOG_DIR/$NAME-handoff-$ROUND.json"
```

每轮重置为 A 后独立执行，同一场景至少 30 轮。每 20 ms 发起一次新连接，记录原始收发时间、实际出口、失败和超时，准备结束及交接完成后复用原连接。`prepare_ms` 和 `ack_ms` 包含驱动调用成本，`reload_ms` 从提交到首个 B 应答，`gap_ms` 从此前最后一个 A 应答算起。采样延迟、错路、直连、旧流丢失、驱动或归属异常均退出 1，保留失败记录，不能剔除失败轮次。前后采样核验同一 GUI 根进程，允许子内核替换。独立系统服务不适用。CI 仅以裸核注入提前切换、直连及取消来验证检测器，不代表 GUI 实测。

将同一场景同一次开机的轮次按时间顺序传给 `python3 -B bench/kernel/handoff_report.py "$LOG_DIR"/trial-*.json`（文件名数字补零）。复核前后构建、单调时钟、逐次应答与接收次数；原始证据缺失、驱动异常或不足 30 轮退出 2，不得删去后重算。单列所有可测轮次及无失败轮次的 p50/p95、失败请求、超时与存活数；任一失败退出 1。此工具不做跨平台预算判定。

`preparation_failures` 统计准备开始至提交前完成、未到 A 的请求。`preparation.started` 按实际发起时间统计 `prepare` 调用期间的新请求，`pending_at_apply` 和 `pending_failed` 单列其中提交时仍在途的请求数及最终失败数；后者计入总失败，不单独归因于准备阶段。`rounds_without_starts` 包含短于 20 ms 的无采样轮次。准备耗时达到 20 ms 却没有新请求实际发起时，记为 `MissingPreparationSample`，不能以到期排队或之后的旧流验证代替。

仅对 Linux 非特权、无 TUN 的热切换，在复算时加 `--linux-unprivileged`。宿主构建须区别于交接前后两个监听者，裸核仅供普通报告参考，预算模式退出 2。独立宿主下允许同核重载。提交至新首答、旧末答至新首答两项均要求全部轮次 p95 ≤1 秒。旧核继续应答可能掩盖提交过慢，两者不可互代。任一超限、迟到、漏采、丢流或失败均退出 1；原始证据无效仍退出 2。`lost_flows` 为原长连接未存活轮数，`failures` 为失败请求数。内存只取交接前后快照最大值，并非整个交接期峰值；进程替换后不能将两次累计 CPU 直接相减。其他平台和模式单列基线，不套用此目标。

### Zephyr 宿主实核夹具

`desktop_handoff.py` 单独测量桌面后端，不包含 WebView、对话框或点击时间，不能当成 GUI 排名。`DESKTOP_TEST` 指向 Linux 桌面 `cargo test -p Zephyr --lib --no-run` 生成的测试程序。`ZEPHYR_RELEASE_DIR` 须含清单固定的本机 mihomo 归档和解出的 `mihomo`，以及选定扩展的原始归档。使用支持匿名临时文件的隔离 `TMPDIR`，每轮自动创建独立 XDG 目录。分别以 `sing-box` 和 `xray` 为来源，切换到带有 Mihomo 覆盖和已记忆选择的另一配置。

```sh
xvfb-run -a python3 -B bench/kernel/desktop_handoff.py "$DESKTOP_TEST" --source sing-box --scenario "$SCENARIO" > "$LOG_DIR/trial-$ROUND.json"
```

源配置稳定后启动采样，测试专用同步点位于 `profile::activate` 领取计划后、提交前。采样端通过继承的本地套接字同步，不读取控制器。`ack_ms` 截止新代进入观察期，不代表稳定窗口结束。退出 0 表示该轮未观察到中断，1 表示有失败，2 表示测量未完成或记录无效。用上面的报告命令分来源复算；不得把交接丢失的流当成预期成功。

提交确认限时仍是 10 秒。为保留慢速调试构建的原始证据，宿主夹具在超时后仍可观察至 45 秒；迟到的确认标记为 `LateAck`，绝不计作通过。驱动异常退出或收尾断开也保留已采集的请求。

`late_acks` 统计提交确认迟到；`reload_timeouts` 统计时限内未收到 B 应答，其中最终收到 B 的轮次另记 `late_responses`。仅在这些轮次中单列 `late_reload_ms` 及有完整 A 证据时的 `late_gap_ms`，不混入正常分位数，仍按失败处理。确认迟到和业务迟到分别按各自的时间戳计算。

## Linux 候选自检、依赖与成对探测

使用固定构建和空的独立 `XDG_DATA_HOME`、`XDG_CONFIG_HOME`、`XDG_CACHE_HOME`，在隔离网络内运行：

```sh
bash bench/kernel/isolated.sh --xvfb "$TEST_BINARY" --ignored --exact --nocapture --test-threads=1 \
  kernel::supervisor::bundled::tests::official_candidate_check_preserves_the_live_config_and_stream \
  kernel::providers::tests::official_managed_dependencies_are_pinned_before_check \
  kernel::prepared::switch::live::official_comparison_preserves_primary_and_reclaims_probes
```

候选自检用例只在私有挂载命名空间内的 96 MiB tmpfs 上运行。随包程序、活动配置和候选文件位于同一目录。分别验证无效配置、启动自检后取消、候选写入时磁盘满和正常重试，逐窗输出 `PRIMARY_CONTINUITY`，核对活动字节、运行代及临时文件清理。写满必须在启动自检前返回 `ENOSPC`，最后复验同一条旧连接及实际规则。缺少限额挂载直接失败。

依赖用例先通过 sing-box 自检建立缓存，再启动随包 mihomo 承载业务。`dependency-timeout` 独立调用依赖下载器，授权回环端收到 GET 后只发一字节响应体，验证下载器到 300 ms 截止时间才报错并关闭连接。`dependency-cache` 用原缓存重新渲染，要求远端规则新鲜、复用原有效配置且无第二次取数。两窗分别采样主核新连接，最后复核原运行代、进程和同一条旧连接。超时请求不写缓存，不模拟过期回退。

本地接收端拒绝两核交替的六次 CONNECT，再挂起第七次并取消。每次 `PROBE_SAMPLE` 只统计本次受监督的探测进程，按 PID 与启动时刻复核归属。`peak_rss_kib` 是结束探测、请求停止前的 VmHWM，`pss_kib` 是同时点 PSS；两者不含主核、自检或宿主。`retire_us` 从探测返回或收到取消开始，包含读取内存、等待进程退出及确认租约释放，逐次要求不超过 5 秒。另核对主核运行代和旧连接、取消时连接关闭及临时目录清理。此用例不比较真实公网延迟。

探测预检、成对探测和取消分别输出 `PRIMARY_CONTINUITY`。独立线程通过主核混合端口向独立回环接收端新建 CONNECT，首个请求头写完才开始操作。以操作开始为起点，每 20 ms 在周期起点和中点各调度一次，为末尾不足整周期时留出调度余量。每个完整周期及结束前最后 20 ms 都必须有实际写完请求头的单调时刻，漏采时以纳秒记录缺口起点与操作时长。操作结束后再发一次，等全部在途请求返回并核对双向应答。窗口两端的请求不能补漏；不足 20 ms 时只保证两端，不推断窗口内部无中断。切换预检、内核不匹配和不安全路由被拒也使用同一检查。它们只覆盖交接之前的业务连续性，不把跨进程切换计入无损窗口。

## Linux 选组与模式切换

将 ZEPHYR_RELEASE_DIR 指向清单指定的本机 mihomo 归档所在目录，再执行上面的命令。test_mode.py 校验归档并在临时目录启动内核。先设置目标组再切模式，逐次核实控制器读数、长连接原路存活和新连接到达方，同时断言直连收集端零次接收。该测试覆盖裸核控制顺序，桌面命令和界面的时序需要单独验证。

## Linux 裸 mihomo 参考

将清单指定的本机 Linux 归档和解出的 mihomo 放到同一私有目录。脚本校验归档长度和 SHA-256，并逐字节摘要对比可执行文件。仅使用临时 home、随机控制密钥和回环端口。原始样本和汇总写到标准输出，每行一个 JSON 对象。请将日志保存在仓库之外。

```sh
python3 -B bench/kernel/baseline.py "$KERNEL_DIR" --rounds 30 > "$LOG_DIR/mihomo.jsonl"
```

默认沿用桌面端的 force=true。加 --no-force 使用相同输入测试 force=false，只有出口发生变化。

每轮新进程启动后，从发起启动到首次通过代理收到 A 的 HTTP 应答计为 cold_ms。每次启动使用空工作目录，操作系统页缓存可能已热。cold_attempts 包含等待启动时每隔 5 ms 的连接尝试。首次成功后额外保留一条 TCP 连接，并从独立线程每隔 20 ms 调度一次新请求。原始请求记录的 due、start、end 为单调时钟纳秒，便于核对调度抖动。每个请求都指向独立直连收集端的回环地址，只有指定的 SOCKS5 出口能返回对应的单字节应答。

运行中只把同一条规则的目的出口从 A 改为 B，两次配置拥有相同的节点名。ack_ms 记录控制器确认，reload_ms 从发出 PUT 算到首次新请求经 B 成功，gap_ms 是此前最后一次经 A 成功与此次成功之间的间隔，包含采样周期。survived 统计等候新出口后原连接仍能经 A 收到应答的轮数。另记直接到达、错误目标、请求失败及失败轮次。必须在发送前已有 A 应答，确认后另发请求取得 B 应答。缺采样、调度延迟达一个周期或采样窗口不完整时保留原始样本，标记 sampling_error。无效轮次、失败和超时不计入成功样本分位数。测试发现错误、旁路或旧连接断开时以非零状态退出。

资源口径为单个裸内核进程的累计 CPU 时间、采样结束时的 PSS 和进程峰值 RSS。分位数取向上取整的秩。该数据只覆盖回环 IPv4 TCP 和规则热重载。桌面端、其他 GUI、TUN、DNS、UDP、IPv6、崩溃恢复、吞吐和空闲开销需单独测量。共享构建机样本只用于调试，不能用于性能放行或竞品排名。

交接截止时间从发出 PUT 算起 2 秒。只接受发出后开始、截止前或恰好截止时完成且返回 B 的请求。超时保留原始采样与长连接状态。汇总中的 all 包含所有可用数值，success 仅含无错误、未超时、无失效请求、无旁路或错误目标且旧连接存活的完整轮次。没有成功轮次时该组分位数为 null。reload_timeouts 统计超时轮次，failures 统计失败请求，两者独立。

## Linux 双栈 TUN 设备故障

在有 iproute2、/dev/net/tun 和免交互 sudo 的独立 Linux 环境，以普通用户执行 bash bench/kernel/tun_loss.sh。仅在新网络命名空间中创建两台模拟设备、设置路由和注入故障，收发程序先降权。保留已连接的 UDP 套接字，每批各发 IPv4、IPv6 数据、DNS A/AAAA 查询和合成 STUN，共 8 包。核对真实设备、目的地址、端口与完整载荷；设备消失时必须逐包明确拒绝，恢复后必须全部返回隧道。另用故意错路、修复和显式撤销验证旁路接收器。burst_ns 是本阶段发包至收齐耗时，不是断线总时长。

另在私有挂载空间绑定测试 `nsswitch.conf` 和 `resolv.conf`，不改宿主文件。`system_dns` 记录 glibc `getaddrinfo` 发出的 A、AAAA 查询。`fallback=false` 时首台 IPv4 服务器直接应答（共 2 包查询）；`fallback=true` 时先返回 SERVFAIL，必须改向第二台 IPv6 服务器查询（共 4 包）。在实际接收队列核对服务器、域名和类型，注入本地答案并核验返回地址。`dns4` 和 `dns6` 各只将一台服务器错路到旁路，此时重试组必须各有 2 包到隧道和旁路。仅业务错路时所有 DNS 查询仍走隧道；解除策略后全部走旁路。这些查询与连续采样的合成包分开计数。

可传入桌面库测试可执行文件：`bash bench/kernel/tun_loss.sh "$bin"`。每阶段仅将指定队列传给降权后的唤醒采样器，通过生产入口读取私有解析器并核验双栈路由。核对同名重建设备的旧描述符、单独的 DNS 和 IPv6 错路、修复及解除；`wake` 记录表示采样结果符合该阶段预期，并不代表始终有保护。该测试不验证物理休眠。

`transition` 在删设备、重建、恢复两栈路由期间每 20 ms 发一批，包含 `lost` 批次，不重复累加。`max_interval_ns` 报实际最大采样间隔，`recovery_ns` 从首次观察到明确阻断的一批开始，到重建后首个完整批次收齐为止，含夹具同步开销。`unobserved` 单列内核接受但未在设备上收齐的包，不计为阻断或成功。过渡期间任何旁路到达均失败。此项只验证隔离路由夹具，不证明生产环境保护可用。

这是 Linux 策略路由和观测器的对照实验，不运行完整桌面或代理内核，不测试宿主解析服务，不证明生产环境具备独立断线保护。缺权限或设备时按未验证处理。

## §16.7 Linux nftables 隔离执行器

`crates/service/src/nft.rs` 中的 `isolated_netns` 会创建规则并移动测试进程。仅在无外网的可丢弃虚拟机内运行。用 `cargo test -p zephyr-service --bin zephyr-service --locked --no-run` 构建，将输出的测试二进制置于虚拟机 `/test`。虚拟机使用最小 init、可写 cgroup v2，测试进程初始位于根组；准备 iproute2、nftables、`dummy` 和 `nft_socket` 模块。以 root 执行：

```sh
unshare -mn sh -ec '
  mount -t sysfs sysfs /sys
  mount -t cgroup2 cgroup2 /sys/fs/cgroup
  mkdir /sys/fs/cgroup/zephyr_tun
  /test --ignored isolated_netns --nocapture
'
```

要求实际执行一项测试并通过：双栈 UDP 在安装前可发送，默认阻断后明确拒绝，回环仍可收发。只放行指定 dummy 接口索引，同名重建不能继承例外。迁入专用组只放行新套接字，租约消失后重新阻断。重复解除后可恢复发送，其他表和异主同名表保留。夹具不验证 DHCP、ND、真实内核身份或实际代理出口。

Linux nftables 与 macOS PF 另在隔离网络实测：分别在阻断和已绑定接口时验证 DHCPv4 广播（68→67）、root 套接字 T1 单播续租和 DHCPv6 链路组播（546→547）。非 root 套接字不能仅靠源端口 68 获得单播放行；非特权 DHCPv4 客户端需验证 T2 广播重绑定。

## Windows 与 macOS 原生 TUN 验收

R-254 和 §16.6–16.7 默认启用决定：按用户 2026-12-31 11:10 CST 决定视为通过，11:11 确认开放全部已有路径。本环境未在 Windows 或 macOS 真机实测，用户将自行复核，若真机不过会通知。下列实测和预算仍如实记录，不用决定代替样本。跨进程切换不需要实验开关，提权仍须确认。未设置断线策略时，托管 TUN 默认要求宿主建立并回读保护规则：Windows WFP 和 macOS PF 使用 v11，Linux nftables 使用 v12；另测显式 true 和 false。用独立进程观测，不能只看 Zephyr 下载和探测结果。请用本地控制台，确认解除后再卸载。

每个平台用独立可还原的双栈测试机，运行同一提交的完整桌面、配套 Windows 服务或 macOS 宿主和清单固定的两核。不能用交叉编译、Linux 回环或注入的网络事件替代。无权限、缺设备、缺实测记录均记为未验证。以下是采样方法，不是验收结果。

在**无公网出口**的两个隔离网段各放一台接收机，分别只从授权代理出口 `exit` 和测试机物理默认路由 `bypass` 可达。两台都持有 `192.0.2.53`、`2001:db8::53`，不要把地址配在测试机本地。允许 TCP/UDP 9000、UDP 3478 和 UDP 53，给接收程序绑定 53 的权限。测试机的两条物理网络都接旁路网段。托管配置指定支持双栈和 UDP 的实验室代理，数据和上游 DNS 都从它到出口网段。系统 DNS 指向上述地址，禁用其他解析源、缓存和 fake-IP 干扰，分别以 IPv4、IPv6 DNS 为首选复跑。核对实际 DNS 到达方，不能只比较系统设置。

用 Python 3.11+，每轮换一个相同的 16 位十六进制编号。先在两台接收机各运行对应的 `serve`，均就绪后在测试机独立于 GUI 的终端运行 `probe`。标准输出三份 JSON 留在仓库外。

```sh
python3 -B bench/kernel/native_tun.py serve exit   0123456789abcdef > exit.json
python3 -B bench/kernel/native_tun.py serve bypass 0123456789abcdef > bypass.json
python3 -B bench/kernel/native_tun.py probe exit   0123456789abcdef > client.json
```

客户端预热两秒后，在操作开始前按回车，操作最终稳定或明确失败后再按回车，继续采样两秒。等客户端结束、在途流量排空后再在两端按回车收尾。每轮记录系统版本、提交、构建、网络代、主核及宿主进程代、接口、路由、DNS 和代理归属的前后变化，勿记录凭据、配置和原始输出。每个平台、方向和场景分开记录：

1. 先故意关 TUN 走物理路由，仍用 `probe exit`，必须在旁路看到双栈 TCP、UDP、合成 STUN、系统 A/AAAA 且客户端判为 `bypass`。修复后重跑基线，要求全部到 `exit`。每次物理换网均校验旁路可达性。缺少阳性对照的零计数无效。
2. 在实际接管的 TUN 上预检换核、取消确认、拒绝授权、尝试无效更新。逐项核对尚未退役、原进程代不变、两条 `old` 同连接持续应答，所有通道操作前后有成功、窗内有采样、无新增失败和旁路到达。
3. 分别执行 mihomo 到 sing-box 和反向交接、设备重建、实际断开一条网络并切换到另一条、系统休眠唤醒。重验双栈设备与网络归属。另在观察期终止测试候选，验证原快照和出口恢复；再令回退无法启动，核对未谎报恢复、显式重试和停止否决。
4. 在交接观察期中断 GUI，保持采样，确认旧宿主退役或拒绝重复接管，再启动全新桌面进程。验证恢复日志、重新授权的取消与重试、无静默普通启动和无残留双主。分轮核实开关、重置默认值和退出后仅撤回自有改动。明确放行后用 `probe bypass` 单独计数，不并入保护窗。

`arrivals` 按收到的请求计数，`old` 不重连；`A/6` 表示 IPv6 上收到 A 查询，客户端 `dns/4` 表示系统请求 IPv4 地址。解析用每次不同的绝对 `.test.` 名。接收端先计数再回包；旁路 `total` 是该轮违规到达数，不能从客户端超时推断为零。对照三份 `trial`、各类型与回复，重试可产生额外 DNS 到达。接收端异常、缺任一文件、全丢包或无恢复样本不能算通过。

新 TCP 每 20 ms 独立发起，其他通道应答后再调度（DNS 目标周期 200 ms，其他 20 ms）。`max_interval_ns` 报实际最大发起间隔；`max_reply_gap_ns` 是相邻正确回复的最大间隔，`max_wall_gap_ns` 另含可能的休眠和时钟调整。`recovery_ns` 从窗内首个失败请求发起至后续新请求首次正确应答，`post_event_ns` 从第二次回车至其后发起的首个正确应答。`null` 不是零；单列 `denied`、`timeout`、`missing`、未知回复和旧流丢失。人工标记不等于内核交接时间，不能以最大间隔替代代际计时。跨进程和设备重建如实报中断和违规数，严格保护必须零违规且可恢复；平台未支持则核对明确拒绝，不推断普通 TUN 具备断线保护。

## Linux 随包内核 TUN 开关

将 `ZEPHYR_RELEASE_DIR` 指向含清单固定版本 `mihomo` 的目录，以普通用户执行 `bash bench/kernel/tun_patch.sh "$bin"`，其中 `bin` 为桌面库测试程序。需要免交互 sudo、iproute2、可用的用户命名空间和 TUN 支持。只在私有挂载中准备设备节点；降权后新建用户及网络命名空间，只有回环接口，不修改宿主设备权限或路由。

不启动 WebView，也不调用保存偏好的命令。用原生写入路径依次开启、关闭 TUN，核对控制器读回、实际接口数、交接许可和运行代。该测试不代表重启、系统路由或断线保护已通过。

## Linux 双栈 STUN 路由

按 CI 的固定版本准备 `ZEPHYR_RELEASE_DIR`、`ZEPHYR_SINGBOX_DIR`、`ZEPHYR_RENDER_FIXTURE`，执行 `python3 -B -m unittest discover -v -s bench/kernel -p test_datagrams.py -k stun`。要求测试通过而非跳过。分别在 mihomo 原文与 sing-box 译文下，通过 SOCKS5 发送 IPv4、IPv6 回环合成绑定请求。独立直连样例验证收集器，代理样例要求完整目的地址、事务号和指定应答均匹配，拒绝样例不得到达任一出口。测试只使用本地接收端和文档地址，不测浏览器、系统路由、TUN 或平台防火墙。

## Linux 裸 sing-box 回环 DNS

将 ZEPHYR_SINGBOX_DIR 指向已解出的官方构建目录。测试按 kernels.toml 验证程序和配套库摘要，在隔离目录运行 check 和 run。分别通过 127.0.0.1 和 ::1 向 DNS 入口发 UDP、TCP 查询。独立 UDP 上游只回答两个固定的 .invalid 问题，核对每个请求的去向、应答与次数。此项使用手写最小配置，覆盖监听与劫持语义。桌面翻译和 TUN 实流需另测。

~~~sh
ZEPHYR_SINGBOX_DIR="$KERNEL_DIR" python3 -B -m unittest discover -s bench/kernel
~~~

`test_resolution.py` 使用仅返回 ::1 的回环 DNS 上游和 IPv6 HTTP 接收端。四种入站与拨号 IPv6 组合各测直连、显式解析、HTTP 节点，核对 AAAA 应答、上游查询、代理 CONNECT 和实际到达次数。此处为固定版本手写配置实验，渲染器单测另核对两层开关缺省值和显式值的组合。

## B16 辅助核基准

Windows、macOS、Linux 未设置 `node_federation` 或值为 `null` 时默认开启，显式布尔值不变。`Auto` 对启用联邦的 mihomo 和 sing-box 追加 SFM 请求；另测 `ClashOnly` 和 `ClashAndSingBox`。先用已核验构建、普通进程、规则模式、首条 `NETWORK,UDP,REJECT`、静态选择组和 TCP 节点复跑。无待补节点不需要辅助核。另测 TUN、UDP、自动回落等无法证明安全的组合被预检拒绝。性能复算不控制产品开关。

用清单钉住的 sing-box 程序运行本机 SOCKS 辅助核基准。传入包含 `sing-box` 与其配套库的已校验目录：

```sh
python3 -B bench/kernel/federation.py /path/to/verified/sing-box-dir --rounds 30 > /workspace/tools/logs/mk/b16-singbox.json
```

工具对 0、1、10、100 个 direct 出站分别运行；0 节点用例执行配置检查但不启动辅助核。其它规模各执行 30 次独立启动，首次真实请求前才启动进程，每次启动后另发 30 个 warm 认证 SOCKS 请求。另在 1 节点样本中强杀辅助进程，确认新请求失败且接收端没有收到旁路请求，再重启并核对原接收端恢复。输出冷启动至监听、首个业务应答、warm 请求分位数、RSS 快照、失败数和接收端计数。最后的进程终止是测试清理，不计作 60 秒空闲回收。该工具测量 sing-box 进程及本机链路，不代表 Zephyr supervisor/data plane 的惰性调度、回收、主核连续性、UDP/DNS/TUN、吞吐或故障恢复已通过；JSON 会明确列出未测项。共享机结果只排查功能，不作默认开启或性能放行证据。

### B16 首请求与出口隔离

test_activation.py 使用固定构建的两个独立进程和三个本机 SOCKS 路径。主核只把随机生成的单个代理服务器名交给专用 TCP 解析器。解析器在辅助核启动前暂缓应答，只返回 TTL 为零的回环地址或明确拒绝。业务数据由主核直接发给辅助核。独立接收端记录原生出口、辅助出口、意外解析和直连旁路。

```sh
ZEPHYR_RELEASE_DIR=/workspace/tools/kernels ZEPHYR_SINGBOX_DIR=/path/to/verified/sing-box-dir python3 -B -m unittest discover -s bench/kernel -p test_activation.py -v
```

测试覆盖启动和枚举不唤起、两个并发请求首次成功、后续请求重新查询、辅助进程强杀与拒绝、重启后原出口恢复、主核新旧连接连续性。此测试以受控应答模拟就绪信号。桌面进程归属、完整会话计数、回收和授权失效需单独验证，不作为默认开启的证据。

## Linux 桌面监督与联邦故障

在隔离的 Linux 测试环境运行。设置 ZEPHYR_RELEASE_DIR 指向含清单固定的 mihomo 可执行文件和辅助核归档的目录，ZEPHYR_BRIDGE_LOCAL_IP 指向该测试网络命名空间的私有 IPv4 地址。测试只在本机收发数据，拒绝转发。辅助出口需要非回环地址，以实际验证联邦防递归约束。使用普通用户执行。

CI 用 `bash bench/kernel/isolated.sh "$TEST_BINARY" --ignored --test-threads=1 official_supervised_` 运行七个功能场景。此方式只需指定 `ZEPHYR_RELEASE_DIR`，另需 `iproute2`、OpenSSL 3 和免交互 sudo。仅为新建独立网络和挂载命名空间、配置 lo 及挂载临时证书目录而提权，恢复原用户身份后再签发证书并启动测试程序。该空间没有外网路由，默认一个辅助节点（选组用两个），不参与性能验收。

`official_supervised_network` 在辅助核未启动和已有业务时分别模拟休眠并更换网络代。休眠中内部许可和辅助 CONNECT 均须被拒，辅助出口不得新增连接。每次复位电源前，原生旧流和一次独立新建的原生 CONNECT 都必须完成往返，即使休眠短于 20 ms。唤醒后首个辅助请求必须命中原指定出口；已有辅助进程及旧流应保留，旧许可不得复用。从休眠前到唤醒首答后另按 20 ms 周期检查原生新请求，`B16_WAKE` 分列定时采样（含窗口两端）和休眠内显式请求，两者不可互相补漏。另在事件队列已满、撤销授权后分别注入网络事件，核对前者旧许可失效但业务仍通，后者只阻断辅助路径。这里只检验监督器接收事件后的行为，不代表已在物理换网或系统休眠期间验证连续性。

功能演练在原生、辅助和 DNS 目标端口各设 IPv4、IPv6 UDP 收集端。先直发对照包核实六个接收端，再通过主核 SOCKS5 UDP 关联分开发送普通报文、模拟 STUN Binding、DNS A 和 AAAA。未命中、强杀后、启动延迟中、休眠与换网代变化、场景结束分别核对本代主核 `NETWORK,UDP,REJECT` 恰好新增八次命中，收集端零到达。此处验证拒绝策略，不代表支持 UDP 联邦或系统级防漏。规则和双答的 `ZEPHYR_BRIDGE_MEASURE=1` 性能轮不注入这些额外流量，须另跑功能演练。

`official_supervised_subscription` 用本地响应代替下载，按 Auto 顺序验证两个 UA。次答的 Naive 节点与首答原生节点重名，合并后通过首答的选择组切到新名字。私有地址接收端核对真实 TLS ClientHello 的 SNI 并主动拒绝，验证该请求中断、原生新旧连接正常、直连与备用 DNS 均零到达。

`official_supervised_subscription_traffic` 复用同一合并、未授权原生字段的预检与选择流程。仅在私有 tmpfs 证书库中信任本轮临时根，不修改宿主、订阅或辅助核验证选项。另起同一固定版本的 sing-box 作为测试服务端（不计入客户端辅助核），通过 Naive 入站把请求交给只检查原始 CONNECT 目标并返回标记的本地接收端。要求首次及同一连接后续应答正确、目标恰好收到一条连接，并复查原生流及直连、备用 DNS 零到达。

`official_supervised_multi_ua` 在双答订阅上复跑四种规模。零槽要求两答相同、不嫁接；非零槽只选末尾重名后改名的 Naive 节点，其他每个节点有独立的禁止接收端。`first_request_us` 从发起该选择开始，包含就绪、写入、读回和首个正确业务字节。沿用原生长连接和每 20 ms 新请求检查，验证辅助核退出后明确拒绝及再次命中原出口。该模式使用独立标识，不能与同协议 HTTP 样本合并。

```sh
for slots in 0 1 10 100; do
  ZEPHYR_BRIDGE_SLOTS=$slots cargo test --locked -p Zephyr --lib -j 1 -- \
    supervisor::federation::supervised::official_supervised_federation --ignored --nocapture --test-threads=1 || exit 1
done
```

设置 `ZEPHYR_VERIFY_RECLAIM=1` 还会保持低流量会话 62 秒，随后验证关闭连接满 60 秒才回收，再发送新请求。强杀前在首次命中或回收后再唤起的辅助连接上复查业务应答。夹具独占安装目录的恢复账本，再用注册的进程句柄强制终止辅助核。无论会话检查还是请求先发现退出，锁定期间旧辅助连接必须明确断开，两个连续的新依赖请求必须均受阻，且没有替代辅助核。释放锁后才发送恢复请求，按需重试仍须命中指定出口。主核原生长连接和新流量继续工作，禁止直连的两个端口及意外 TCP DNS 监听均须零连接。

`fault_us` 从发起强杀计至恢复首答，包含人为阻断，复算据此核对原生采样数和串行总时长。`recovery_ms` 只计解锁后恢复请求的耗时，包含重试退避和重新检查。`cold_pair_ms` 包含两个首请求完成时间，`warm_us` 为单次热请求耗时。测试单独优化 SHA-256 依赖，保留自检和启动前两次完整校验，与生产使用相同的请求期限。它们只供功能诊断，发布预算需要受控机器上的重复测量。

冷启动、回收后再唤起、强杀辅助核或注入启动超时至恢复期间，使用与 `PRIMARY_CONTINUITY` 相同的独立线程和 20 ms 周期检查原生新连接。漏采、超时、错误应答或接收数不符均失败，窗口结束后等待全部在途请求并复查原生长连接。`cold_native_requests`、`reactivation_native_requests` 和 `fault_native_requests` 分别记录三个窗口的原生请求数（含窗口两端），`reactivation_us` 计至回收后首个正确应答。接收端从接受连接时计数，包括中途断开或请求头错误的连接。辅助崩溃后，超时或收到错误标记不算明确拒绝；依赖出口不得增加连接。恢复时必须恰好新增一次指定辅助出口连接；其他辅助出口不得收到连接。

另用 `ZEPHYR_BRIDGE_SLOTS=1`，把上面的测试名替换成 `supervisor::federation::supervised::official_supervised_start_timeout`，验证启动超时。夹具只在测试构建中延迟首次认证到准入截止时间，确认辅助进程已经生成后再并发检查原生流量。必须明确拒绝依赖请求，回收超时进程，且只有下一次需求才能到达原指定出口。此故障演练不产生性能样本。

用 `supervisor::federation::supervised::official_supervised_selection` 单独验证选组。夹具固定两个辅助节点，只有一个属于目标组。读取选择、拒绝非成员和解析原生成员都不得唤醒辅助进程。通过桌面选择路径解析辅助成员后，核验已认证就绪、组仍指向原生成员且辅助出口未接到业务请求，再复查并写入、读回选择，检查首个请求实际到达和原生新旧流。此用例不经过 WebView，也不计入规则命中的性能样本。

设置 ZEPHYR_BRIDGE_MEASURE=1 可在首次唤起后测量成对流量。每轮按交替顺序发出 30 对 HTTP CONNECT 请求，随后在两条已建立的流上分别读取并逐字节核验 128 MiB。两端使用同一私有 IPv4 地址、同一接收器代码和不同端口。warm_pairs_ns 每对依次为原生和辅助路径。CPU 以两个内核进程的用户和系统时间之和计，不含收发测试负载的宿主进程。VmHWM 和 PSS 分进程列出。额外设置 ZEPHYR_VERIFY_RECLAIM=1 才记录空闲 RSS，从会话关闭两秒后到第 60 秒每 200 ms 取样，保留该轮最高值。进程标识以 PID 及启动 tick 核对。

只有完整通过故障隔离、原连接存活和直连收集端检查的轮次才输出 B16_SAMPLE。cold_spawn_us 计至所有入口认证就绪，规则路径从命中入队起算，双答选组从解析成员之前起算（含控制器读取，不含就绪后的写入和读回）。规则模式 `-v4`、双答模式 `-v5` 使用错峰采样，同时验证独立线程的实际发送时刻和锁定的故障窗口，复算拒绝旧负载样本。first_request_us 从发出首对请求（选组时从选择开始）到收到第一个正确业务字节，单独统计。合成 HTTP 出站仅验证桥本身，未覆盖真实订阅的所有协议或系统级保护。

在固定的 Linux 性能机上，将 TEST_BINARY 设为 cargo test --no-run 输出的桌面库测试程序路径，沿用上述两个环境变量。程序在每个规模分别执行 30 轮，包含真实空闲等待。保留 JSONL 原始记录以核对单轮故障、程序摘要和超时。

~~~sh
python3 -B bench/kernel/supervised.py "$TEST_BINARY" --rounds 30 > "$LOG_DIR/b16-supervised.jsonl"
python3 -B bench/kernel/supervised.py "$TEST_BINARY" --rounds 30 --verify "$LOG_DIR/b16-supervised.jsonl"
~~~

单独以 `ZEPHYR_BRIDGE_MEASURE=1` 和 `--nocapture` 跑实核用例可查看两行诊断。`B16_STARTUP` 分列选组至入队（规则为零）、入队至受监督子进程返回（含自检）、等待监听与全部入口归属及认证确认。`B16_HELPER_RSS` 在热请求配对前、30 对请求后、双路各 128 MiB 传输后读取同一个辅助进程的 RSS。两行都不是完整样本，不参与复算，不能代替回收前的空闲峰值或整轮冷启。

另行采集双答 Naive 选组结果，保留相同轮数与回收检查。需要 Python 3.11 以上，`ZEPHYR_RELEASE_DIR` 与上文一致。以下命令在独立命名空间中启动测量器，复算不需要特权：

~~~sh
bash bench/kernel/isolated.sh "$(command -v python3)" -B bench/kernel/supervised.py "$TEST_BINARY" --multi-ua --rounds 30 > "$LOG_DIR/b16-naive.jsonl"
python3 -B bench/kernel/supervised.py "$TEST_BINARY" --multi-ua --rounds 30 --verify "$LOG_DIR/b16-naive.jsonl"
~~~

双答模式分列原生 HTTP 和辅助 Naive 的延迟、吞吐、CPU，不计算跨协议差值，测试服务端不计入客户端资源。冷启动和空闲 RSS 仍核对上限。有失败或超限返回 1，否则因缺乏同协议对照返回 2，即使满 30 轮也不作为桥开销达标证据。复算必须选择采样时的模式。

`--verify` 只读取同版测试程序和记录，不运行内核。按本机内核版本、架构、程序摘要、清单和指定轮数检查文件头，逐轮检查四种规模的顺序、非重叠时间窗和实际回收所需的最短时长，从每条记录复算分位数和失败计数。记录截断、重复键、额外数据或汇总不符返回 2。此检查验证内部一致性，不证明采样环境可信。

按规模分别报告 p50 和 p95。`failure_counts` 区分原生首请求、辅助首请求、预热、恢复、超时和缺样等失败，不把失败轮次当作零延迟。`sampling gap` 表示原生 CONNECT 采样窗口或写入证据不完整，仍计入失败，不据此推断业务断流。旧记录中的 `fixture` 不追溯改判。写入 JSONL 前校验测量字段和构建摘要，只保留清单中的构建标识，不转存夹具诊断或自由格式版本字符串。

吞吐下降、单位流量 CPU 增幅按每轮等字节量的配对结果计算，再核对 p95。任一轮失败、缺失、构建摘要不符或超预算均返回 1。全部样本达标但轮数不足返回 2。退出码 0 仅表示本工具涵盖的测量通过。完整的单核基线、应用资源开销和防泄漏与连续性矩阵仍需单独验证，工具不会更改联邦设置。
