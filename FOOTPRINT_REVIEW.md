# Young Router 安装包、目录与内存专项报告

更新日期：2026-12-31；包体对照与进程采样记录于 2026-12-30。

**当前结论：本轮已确认的内存保留问题已完成源码修正和隔离回归；根单测 1,345 项、独立 UI 316 项、IPC 集成 15 项全部通过，桌面特性编译检查及格式检查通过。实际安装应用未部署这些最新补丁，其内存改善仍未完成运行验收，不能宣称运行中的内存问题已解决。**

遵循本线程边界：不重复部署或重启，不清理真实缓存或草稿，不修改真实运行配置，不新增付费模型请求，没有提交、推送或切换分支。共享工作树包含其他会话的未提交修改，本报告不将它们的全部差异算作占用优化。

## 1. 本轮内存修正

### 1.1 断开请求重试回调的强引用环

[stream.rs](src/gateway/stream.rs) 的重试 slot 使用 `OnceLock<Weak<...>>`；[gateway.rs](src/gateway.rs) 的 generation follow-up 回调也弱存储。真正执行的请求、返回流、递归恢复和 follow-up 继续保留必要强引用，避免 dispatcher 经回调反向永久持有自己和请求 JSON，也避免为了消除引用环而提前禁用重试。

### 1.2 共享只读请求，缩短深复制寿命

- [response_stream.rs](src/gateway/response_stream.rs) 与流式交付路径共享 `Arc<Value>`，替代长期持有的多份请求深复制。
- 图片回退修改使用 `Arc::make_mut` 隔离；强制探针保持独立副本。普通非图片请求不再无条件构造图片失败分支的可变请求。
- [gateway.rs](src/gateway.rs) 在 trace 构造后释放旧上下文快照。
- [context_window.rs](src/gateway/context_window.rs) 先测量再决定是否缩短；窗口内直接返回，超限迭代借用当前候选、移动缩短结果，减少重复复制而不改变截断语义。

已有共享请求回归检查指针共享、写入隔离和最后持有者释放。

### 1.3 大资源按需读取

[admin.rs](src/admin.rs) 的 Web 大资源交付改为下游拉取驱动的 64 KiB 分块；客户端不接受 gzip 时流式解压，接受时直接交付压缩内容。认证在打开文件前完成；原始文件优先、gzip fallback 和直接压缩资源路径边界有隔离测试。

64 KiB 是读取块大小，不是请求或全进程内存上限；解码器、HTTP/TCP 缓冲及其他请求状态仍占内存。

### 1.4 journal Pending 取消所有权与共享回放

[admin.rs](src/admin.rs) 为待执行写请求增加 `JournalOwner`：

- 未开始即取消、执行异常或未完成所有者丢弃时，清理其自身 Pending，关闭通知通道并唤醒重复请求等待者。
- 通过通道身份辨别认领代际，旧所有者不能覆盖或移除同 ID 的新认领。
- 已经开始的操作由执行任务持有认领直到结果登记；HTTP 等待者取消不放行仍在执行的 `spawn_blocking` 写入，防止同 ID 重试重复写入。
- journal 最多保留 128 项。全部被执行者占用时，对新的不同 ID 返回既有可重试错误，不逐出正在执行的认领。
- 完成回放共享原始 `Bytes`，保留状态码、重复响应头和原始字节，不再为每次回放深复制并重新序列化整份 JSON。

既有完成回放期限保持 5 分钟，到期条目在下一次认领时回收，不是后台定时释放。不能安全中止的执行中写入不会因为 HTTP 断开而被强行清空。128 是 journal 项数上限，不是全进程字节上限。

独立源码审查未发现新的确定缺陷；其提出的验证缺口已补测：完成缓存到期/容量逐出后弱引用失效，原始非规范 JSON 字节、202 状态和重复响应头精确回放，以及认证 IPC handler 取消后同 ID 重试。

### 1.5 原生托盘无人领取的回复

[ui/src/api.rs](ui/src/api.rs) 增加明确的 `dispatch_no_reply`，只用于 [ui/src/lib.rs](ui/src/lib.rs) 中原生托盘的 autostart 和 service start/stop/restart/reload/health 调用。

完成后仍刷新快照、报告成功或错误，但不再把回复永久放进 `replies` 等待不存在的 `take()` 消费者。普通等待回复、即时保存逻辑 ID、序列写队列、认证、退出登录及晚到回复保护保持原语义，未降低既有断言。

托盘回归连续处理 2,048 次完成，回复未累积；独立审查复跑聚焦及完整 UI 测试均通过。未更新或点击实际安装应用的托盘，因此这不是安装应用的交互验收。

### 1.6 本机 Codex 目录缓存有界化

[src/native_codex_catalog.rs](src/native_codex_catalog.rs) 不再按每次可执行文件身份变化无限保留旧目录：

- 成功目录最多缓存 8 个可执行路径，每个路径最多一代成功目录。
- 失败或空结果保持可重试，不占成功目录 FIFO 容量，不挤掉有效 fallback。
- 在读取元数据前登记有界观察令牌，防止较早观察或较晚完成的加载覆盖更新的缓存。
- 逐出成功路径会使其未完成重载失去发布资格，避免旧任务重新放回已逐出的路径。
- 元数据读取、可执行加载、模型行复制和被逐出目录的销毁均在缓存锁外。

最初独立审查发现“失败候选挤掉有效 fallback”和“旧元数据观察替换新代”两项回归，随后先加失败测试复现；又补测已逐出路径的旧重载不能复活。修正后 16 项目录测试通过。测试覆盖真实回滚到较早 mtime 的情形，不按修改时间大小判断代际新旧。

这些测试使用注入加载器、同步通道或临时假可执行文件，不运行已安装客户端，不访问真实外部目录服务。

### 1.7 job 订阅队列有界化

[src/activity.rs](src/activity.rs) 修正断开消费者仍无限保留 job 结果的问题：

- 每个订阅最多排队 128 条 job 事件，编码后的 job 负载预算为 8 MiB。
- 超量会退休并清空该订阅；后续 poll 走现有 HTTP 410 `subscription_gone`，不会一边丢终态结果一边假装成功，也不谎称 resync 能恢复它。
- 5 分钟空闲租约在 subscribe、publish 和该订阅 poll 时顺带检查，没有后台过期计时器。
- 大结果在订阅间共享；负载计量、出队后大对象复制和保留负载销毁在订阅/队列锁外，不增加 Core 全局读锁。
- 普通 running/done/failed 内容及顺序、主题过滤和原有 32 条普通事件溢出后的 snapshot/resync 语义保持不变。

重要限制：终态 job 结果没有权威重读接口，退休后重新订阅不能恢复已丢失的结果；明确失败替代无界积压，不等于实现了持久化恢复。8 MiB 是每订阅编码负载预算，不是堆内存精确值或全进程上限。完全没有后续操作时，空闲队列不会恰好在第 5 分钟被后台释放。

独立审查重新运行 43 项 activity 测试通过，包括 9 项新队列回归，未发现新的确定缺陷，原有断言未削弱。

## 2. 生命周期验证与最终源码检查

### 2.1 实际 Delivery body 的隔离释放测试

新增 [stream_memory_tests.rs](src/gateway/stream_memory_tests.rs)，用真实 `Delivery` 及其返回 body 覆盖 6 条生命周期：未轮询即丢弃、收到协议终态、消费中取消、嵌套重试完成、嵌套重试取消、已公告但未消费的 deferred body 丢弃。测试检查回调/请求弱引用、Shared 释放、并发许可归还与上游释放计数。正常完成用例的上游故意不发送 HTTP EOF，确认协议终态能够结束交付。

同文件另有第 7 项认证 IPC 回归：使用临时应用和真实 handler，阻塞 Core 写入后丢弃原等待 future，以同 ID 重试；回读结果和 Core revision 均为 1，后续回放字节相同，未执行第二次写入。它走真实认证与 IPC 调度代码，但不是通过真实 TCP 断开或安装进程执行的测试。

证据限制：Delivery 测试的请求弱引用来自重试回调捕获，不是直接暴露 body 内部的私有 Arc；`collect()` 会销毁 body，不能证明下游仍持有已终止 body 时的释放时点；重试调度闭包是测试构造，不能替代完整生产请求图验收。

### 2.2 本轮集中验证

下表结果已回读实际日志，不仅采用执行者报告。内存专项包含在根单测中，不能重复累计成额外独立覆盖。

| 验证范围 | 实际结果 |
| --- | --- |
| 内存聚焦：activity 43、journal 11、Delivery/认证 IPC 7、目录缓存 16 | **77 passed，0 failed** |
| 根 binary 全量单测 | **1,345 passed，0 failed** |
| 独立 UI 包全量测试 | **316 passed，0 failed**；doc-tests 0 项，成功 |
| 隔离 `ipc_contract::*` 运行时集成 | **15 passed，0 failed** |
| `cargo check --features desktop --bin young-router` | **通过**；未链接或启动安装应用 |
| 根 crate 与独立 UI 格式检查 | **均通过** |
| `git diff --check` | **通过** |

测试使用已有构建脚本的 `YOUNG_ROUTER_UPSTREAMS_CHECKED=1` 离线入口，没有重新执行上游版本网络检查。编译仍有本轮范围外的 warnings；未把 warnings 改写成失败，也未为消除它们扩展修改范围。

主要实际命令：

```bash
YOUNG_ROUTER_UPSTREAMS_CHECKED=1 cargo test --locked --offline --bin young-router -- journal_ stream_memory_tests:: native_codex_catalog::tests:: activity:: --test-threads=1
```

```bash
YOUNG_ROUTER_UPSTREAMS_CHECKED=1 cargo test --locked --offline --bin young-router -- --test-threads=3
```

```bash
YOUNG_ROUTER_UPSTREAMS_CHECKED=1 cargo test --locked --offline --test runtime -- ipc_contract:: --test-threads=1
```

```bash
YOUNG_ROUTER_UPSTREAMS_CHECKED=1 cargo test --locked --offline --manifest-path ui/Cargo.toml
```

```bash
YOUNG_ROUTER_UPSTREAMS_CHECKED=1 cargo check --locked --offline --features desktop --bin young-router
```

```bash
cargo fmt --all -- --check
```

```bash
cargo fmt --manifest-path ui/Cargo.toml -- --check
```

```bash
git diff --check
```

集中验证原始记录位于本轮临时证据目录 `yr-memory-final.SXGV5I`：`root-unit.log`、`ipc-runtime.log`、`ui-tests.log`、`desktop-check.log` 和格式/空白检查日志；所有命令退出码均为 0。目录缓存另保留先失败、后修正的三份日志；托盘保留聚焦与全 UI 原始日志。

**这不是完整 `cargo test` 全仓验收。** 本轮运行时集成只选择 IPC 合约；其他并行会话负责的路由、供应商事务等完整 runtime 验证没有在这里重复运行。共享工作树仍有并行修改，结果只覆盖各命令编译时的源码，不承诺所有后续修改。

### 2.3 保留此前的混合结果

此前包体/生命周期收尾记录为：127 项聚焦单测通过、所选 runtime 111 项通过/1 项失败、UI 当时 310 项通过。失败项 `stream_continuation::continuation_recovery_stops_during_a_long_cooldown_before_the_first_attempt` 随后单独重跑通过，但不能把此前整轮改写成全绿。

本轮未修改该恢复路径，也未用本轮 IPC 通过替代它的稳定性证明。更早完整 runtime 的失败记录同样不因为根单测通过而自动消失。源码/隔离检查、真实服务行为和安装包验收始终分层记录。

## 3. 实际进程内存：测到了什么

### 3.1 目标身份与非受控单点

记录中的目标 PID 为 1696，可执行路径为 `/Applications/Young Router.app/Contents/MacOS/young-router`，独占本机数据面端口 12390，使用原运行目录。此为采样当时的身份，不是承诺交付时 PID 仍不变。

一次 `vmmap -summary` 记录：physical footprint 341.6M、malloc 活跃分配 218.9M、dirty+swapped 碎片 63.2M（23%）、IOSurface 区域约 32.5M，均保留工具原始单位。385G guard 区域没有驻留，不是占了 385 GB 物理内存。

这些指标存在重叠，不能相加。heap/leaks 检查也会使换出页重新驻留；进程同时处理真实流量。因此不同时间单点不能作为补丁前后内存下降百分比。

### 3.2 同一进程的 36 次只读目录请求

对 PID 1696 串行执行 3 批、每批 12 次本机只读 `GET /v1/models`，批内间隔 0.4 秒，最后再等 5 秒。36 次响应均为 30,830 字节、80 个模型；三批中位响应时间为 117.92、114.56、117.68 ms。该路径读本地目录，不触发真实模型生成。

| 阶段 | Physical footprint（约 MiB） | malloc 活跃分配（约 MiB） | 活跃分配数 |
| --- | ---: | ---: | ---: |
| 批次前 | 636.8 | 378.2 | 1,525,466 |
| 第 1 批后 | 637.4 | 360.9 | 1,438,673 |
| 第 2 批后 | 638.0 | 294.7 | 1,414,669 |
| 第 3 批后 | 547.7 | 294.7 | 1,414,691 |
| 再等 5 秒 | 547.7 | 294.2 | 1,410,628 |

这段短窗口未见目录请求逐批累积；不是补丁前后对照，不能把下降归因于本次优化，也不能外推到生成取消、递归恢复或托盘操作。

### 3.3 两套分词器的固定开销

用项目相同的 `tiktoken-rs` 0.12.1，在两个新进程中分别正序、倒序初始化 `cl100k_base_singleton` 和 `o200k_base_singleton`。探针只用合成文本，以 `System` allocator 包装器统计逻辑请求分配，不建网关、不访问外网。

| 阶段 | 逻辑活跃分配字节 | 活跃分配数 |
| --- | ---: | ---: |
| 基线 | 612 | 3 |
| 仅 cl100k 先初始化 | 13,696,176 | 302,846 |
| 仅 o200k 先初始化（另一进程） | 27,443,270 | 603,013 |
| 两套均初始化 | 41,138,834 | 905,856 |
| 再执行 4,000 次计数（每套 2,000 次） | 41,138,834 | 905,856 |

两种初始化顺序均稳定在约 **39.2 MiB**，重复计数后不继续增长。这是合成探针中的固定逻辑分配，不是实际应用 RSS、allocator usable size 或 footprint。两套计数语义不同，没有为节省内存而互换词表。

`leaks --noContent --nostacks` 曾报告约 39.1 MiB 的疑似泄漏。缺少分配栈与对象内容，不能确定它是真丢失的请求，或仍存活但扫描器未识别的分配；数字接近不证明它就是分词器，也不证明存在同等规模的请求泄漏。

## 4. 安装包与目录优化：保留原有结论

### 4.1 固定版本包体对照

使用既有独立构建目录中的固定基线 `1928faea390652d373a287b32f81119b7765ffbe` 与候选产物，锁文件一致；不把后续并行 UI 功能迁移当作瘦身收益。候选不是仅改压缩开关的单变量实验，也不是最新共享工作树发行包。

| 对象 | 基线字节数 | 候选字节数 | 减少 |
| --- | ---: | ---: | ---: |
| ZIP 下载文件 | 38,690,942 | 36,474,163 | **5.73%** |
| app 普通文件逻辑总量 | 98,140,466 | 72,521,120 | **26.10%** |
| 原生可执行文件 | 71,368,816 | 61,225,296 | 14.21% |
| Web 资源逻辑总量 | 26,494,943 | 11,019,105 | 58.41% |

ZIP 约 36.90 → 34.78 MiB；app 约 93.59 → 69.16 MiB。ZIP 本来就会压缩原始资源，不能把展开布局减少 26.10% 当作下载节省，也不能把逻辑字节等同于 APFS 独占物理空间。

已实施：

- [Cargo.toml](Cargo.toml) release 符号剥离、ThinLTO；[ui/Cargo.toml](ui/Cargo.toml) 独立 UI 的体积优化、ThinLTO、单 codegen unit 与调试信息剥离。
- [scripts/build-web.sh](scripts/build-web.sh) 移除 WASM name section，生成无时间戳 gzip WASM/字体。
- [scripts/build-macos.sh](scripts/build-macos.sh) 与 [Dockerfile](Dockerfile) 显式选择资源，避免同时打包原始及压缩的大文件。
- [scripts/dev-macos.sh](scripts/dev-macos.sh) 按已有同步规则处理旧资源，避免原始旧文件优先遮蔽新压缩文件。

独立检查核对两份 ZIP 的 CRC、归档与 app 文件哈希、gzip 解码内容、严格签名一致性。它们是 ad-hoc 签名的 arm64 比较产物，不代表 Developer ID/notarization、最新安装包或 Linux/Docker 验收。本轮没有重做 release 包、WASM 或安装同步。

### 4.2 构建目录增长源

根 crate 和独立 UI 的 dev profile 使用 `debug = "line-tables-only"`、`split-debuginfo = "packed"`。既有小型重复链接实验：unpacked 散落 `.rcgu.o` 路径三轮为 10/20/30，packed 为 0/0/0 并生成 dSYM。它支持减少该类路径增长，不证明全部 target 有容量上限；旧产物不会自动消失。

移除 [scripts/dev-loop.sh](scripts/dev-loop.sh)、Web/macOS 构建入口的隐式年龄裁剪，以及 Docker 中无用的裁剪脚本复制。原因包括与 Cargo 锁缺乏统一互斥、旧父时间戳漏掉新子文件、自定义 target 未跟随、硬链接/APFS 统计不能代表可回收量。

[prune-build-cache.sh](scripts/prune-build-cache.sh) 手动脚本保留，但未修成安全通用清理器；没有运行它清理真实缓存，也没有新增自动删除策略。部署脚本样例只在临时 fixture 中测试，不代表清理真实目录。

一次较晚只读目录记录：

| 目录 | KiB | 约 GiB |
| --- | ---: | ---: |
| 根 target | 7,285,060 | 6.95 |
| ui/target | 2,380,252 | 2.27 |

这是历史非原子快照，不是当前实时值。硬链接与 APFS clone/快照共享影响物理统计，不能将历史目录缩小归因于本线程释放了相同数量的磁盘空间。

## 5. 尚未完成的运行验收与具体阻塞

本轮没有把最新内存修复同步到正在使用的 macOS 应用；遵守用户明确要求的不重复部署、不重启。因此以下仍为**未完成**：

1. 同一实际目标进程中，真实生成成功、取消、递归重试与 follow-up 完成后的分配释放和受控内存曲线。
2. 最新托盘无回复调用、journal 取消、目录缓存代际替换和订阅溢出在实际安装应用上的行为及内存回读。
3. 实际管理端认证后的 gzip/identity 大资源一致性、慢消费者与断开释放；当前没有获得可用的已认证 Web 会话，未绕过认证或读取凭据。对数据面 12390 的匿名 `/ui/*` 通用 404 不算这项验收。
4. 当前全部并行变更的完整 runtime、最新跨平台发行包和 Docker 验收。

用户此前提供的 Messages 桥接实际流量成功记录属于另一修复的运行证据，不替代本轮内存补丁验证。没有通过清缓存、清草稿、改配置、重启或新增付费请求来制造“干净基线”。

**交付状态：内存保留边界的源码修正、隔离回归、桌面特性编译检查和报告已交付；实际安装应用的内存改善验收仍未完成。** 未提交或推送，未扩展到供应商事务、探测取消或路由功能修复。
