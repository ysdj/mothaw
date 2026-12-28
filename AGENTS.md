# Young Router Rust 仓库约定

本文件记录跨模块约定和开发循环。实现细节以源码、测试和 README 为准，不在此复制大段协议说明或事故记录。Python 旧仓库中的 Python、React Native、多宿主 IPC 和脚本命令不适用于当前 Rust 仓库。

## 结构与边界

- Rust 网关、配置、客户端集成和运行时逻辑位于 `src/`。共享 egui 界面是独立 crate `ui/`。`tests/runtime/` 中的集成测试通过 `tests/runtime.rs` 组装。`scripts/` 只包含仓库实际维护的构建和依赖更新脚本。
- 先沿现有模块和类型找到行为所有者。协议转换、模型目录、上下文窗口、客户端配置及其派生字段应有单一来源；不要在不同入口重复推导同一语义。跨模块行为变化时同时更新调用路径与聚焦测试。
- 处理配置和客户端文件时遵循现有 staging、校验、revision 和 apply/reload 生命周期。不要绕过已有所有权边界直接写运行配置或用户文件。测试外部客户端文件时使用隔离的临时 home。IPC 合约变更同时检查 `src/admin/ipc-v1.schema.json`、`src/admin/protocol.rs`、实际处理器和运行时测试。
- 公开模型名是大小写敏感的身份；模型上下文和推荐窗口使用共享 registry，`[1m]` 等模型 ID 后缀也按现有解析器贯穿目录、路由和客户端设置。不要在 listing、picker 和请求入口各自重算。
- 数据面只按目标 wire 做必要转换。保留未改写 header、工具和内容顺序、事件语义及上游明确终止错误；任何有意改写都配聚焦回归测试。流式检查读到 wire 的终止事件，核对部署和尝试次数，不以 HTTP EOF 或本地通用错误推断上游结果。
- 日志和测试输出不写入 prompt、消息正文、授权头或 API key。涉及外部站点或供应商的验证使用隔离配置；运行时目录同一时间只允许一个服务实例写入。
- 不手改构建产物、生成的 WASM/bundle、打包目录或已安装应用来代替源码修改。使用已有构建脚本生成它们。
- 工作树可能有其他未提交任务。只改本任务范围，保留已有用户改动；同一文件有并行改动时用精确补丁，不覆盖或整理无关内容。
- 性能与交互默认采用无锁或锁外路径。只读 IPC、页面导航、状态轮询和后台刷新不得等待 Core 全局锁。优先使用原子 revision、不可变共享快照、独立存储读取或 try_lock 后立即返回，避免用 Mutex/RwLock 把整个页面或其他请求挂起。只有不可避免的短事务写入才允许持锁，并且不得在锁内做网络、磁盘扫描、模型目录生成或 UI 等待。
- 不要用 loading、后台刷新或任意单个请求禁用整个页面。已有配置可继续编辑和切页，操作应合并重复刷新并在结果到达后按 revision 合并。发现一个卡顿路径时，横向检查同类入口，尤其是 snapshot、files、logs、editor、客户端设置、供应商读取和同步。
- 沿用旧版 Python 仓库中仍适用的单一来源、职责边界和最小改动原则。不要迁入 Python/RN 专用目录规则、脚本命令或和当前 Rust 工具链无关的发布流程。

## 迁移与客户端验收

- 对照原实现时检查输入来源、默认值、冲突顺序、持久化、刷新时机和客户端实际行为。先用失败用例复现，再在修改后的进程走同一条路径；不得用源码搜索或单个 HTTP 200 证明迁移完成。
- Codex 本机 API 的地址、凭据承载位置和模型目录是一组配置。启用时优先使用当前网关的 `/codex/models`，切回直连要还原原有设置。静态 `model_catalog_json` 优先于提供商 URL；不覆盖第三方目录，不写空目录或悬空指针。不要手改 `models_cache.json`，也不要写全局 `model_context_window` 代替按公开名发布窗口。
- 对同一公开名交叉检查普通 `/v1/models`、带 `client_version` 的 `/v1/models` 和 `/models`、专用目录及托管静态文件。区分上游输入上限、公开窗口、最大窗口和有效比例。用实际客户端二进制、隔离 home 和本地模拟上游复查 `token_count` 的 `model_context_window`。新进程的结果不能证明旧会话已刷新。
- Claude 要分别验收 Code、Desktop 主聊天及 selector。核对公开别名、`behaves_as`、`[1m]` 后缀和 `runtime.max_input_tokens`；按当前插件启用状态确定设置文件唯一写者，不把安装痕迹当作接管。改动会写客户端文档时，验证取消、应用、外部冲突、重启和落盘回读。
- 路由和流式变更区分首响应、首帧及终止事件。已交付内容不可重放，只有存在可用兄弟部署才能切换；普通断线和明确的上游错误要分开处理。模型查询只复用同一凭据的有效记录，手动刷新不重复发起上游请求。
- 同步文件跟随独立运行根目录；编辑冲突不得部分写入，测试删除传播、重启和并发。一次性探针、临时配置和日志放系统临时目录，结束时停掉自己创建的实例。

## Rust 开发循环

**默认同步到用户正在使用的 macOS Young Router.app。** 改动 Rust 网关、桌面或共享 UI 后，完成聚焦测试，在仓库根目录执行 `scripts/dev-loop.sh --wait`，核对输出的应用路径、PID、原监听端口和改动对应的行为。用户明确要求不重启、仅审查、目标不安全或当前任务会被中断时，说明原因和未完成的验收。只改说明或测试无需重启。

- 日常一条命令 `scripts/dev-loop.sh` 提交后台任务；`queued` 不是完成。用 `scripts/dev-loop.sh status` 核对最终状态。`prepare` 只预热 desktop debug 增量编译，不能当作部署。Rust 新代码必须经过编译；日常不跑 release、WASM 重建或整包安装。
- 默认检查 `/Applications/Young Router.app`、本机 12390 和 `~/.young-router`。自定义安装位置或端口用 `--app` 和 `YOUNG_ROUTER_APP_PORT`。目标缺失、存在多实例、身份或端口不符时停止并报告，不自动另开实例，不按名称杀进程，不覆盖发行签名。重启可能中断请求，先保存编辑。
- 先构建、校验配置、准备并验证签名，再切换整个应用包。保留现有资源和运行目录。必要时用 `scripts/dev-loop.sh restore --wait` 恢复首次同步前的应用包；不回滚用户数据。更新失败后核对原进程或回退结果。 桌面托管 worker 的运行时变量仅允许在只读配置预检进程中临时提供，不能跳过配置校验、伪造用户变量或将预检值带到实际应用。
- 仅在需要隔离时使用 `--isolated`，例如测试伪上游、会写客户端文件、故障注入、并行工作树或用户明确要求。`scripts/dev-loop.sh --isolated --wait` 启动临时网关，`desktop --isolated --wait` 启动临时桌面；用 `status --isolated` 和 `stop --isolated` 管理。独立的 `YOUNG_ROUTER_DEV_ROOT`、`YOUNG_ROUTER_DEV_PORT`（默认 12490）只适用于隔离流程，不得指向真实数据。结束后停掉临时实例。隔离测试不能替代当前 app 同步。
- 变更模型窗口时用 `scripts/dev-loop.sh --wait --expect-context gpt-6.3-astra=500000`（按实际公开名和值调整）交叉检查四个发现入口。`--probe /codex/models` 只检查 HTTP 状态。桌面交互要在同步后的窗口实际操作，并检查结果和还原；仅健康检查和命令单测不算窗口验收。无法实测时明确说明。
- 运行 `python3 -B -m unittest discover -s scripts -p 'test_dev_*.py'` 验证开发脚本；`scripts/dev-loop.sh check` 检查格式和编译，`scripts/dev-loop.sh test` 透传 Cargo 测试参数。

## 测试与构建

1. 格式检查：`cargo fmt --all -- --check`。编辑期间可运行 `cargo fmt --all`。
2. 先跑聚焦测试。根 binary crate 的单元测试使用 `cargo test <filter>`；运行时集成测试使用 `cargo test --test runtime <filter>`，filter 可用模块名或测试名，例如 `context_window`。
3. 跨模块或协议改动跑完整 `cargo test`。构建配置或特性相关改动再运行相应 `cargo check`/`cargo build`，不要只凭单测推断目标平台构建成功。
4. 需要复现服务行为时优先使用上面的单次命令。按目标请求验证部署、尝试次数、状态及响应内容，流式测试必须读到终止事件。
5. 原生桌面用 `scripts/dev-loop.sh desktop --wait`。网关就绪不代表窗口行为已验证。Web 资源单独执行 `sh scripts/build-web.sh`，打包入口为 `sh scripts/build-macos.sh`；运行前检查生成目录和工作树，区分隔离进程和真实安装包。

验证深度随风险递增。纯逻辑改动用聚焦测试，协议、路由、持久化或客户端集成改动还应覆盖相应运行时集成测试；只有需要实际服务或宿主才能证实的行为才启动它们。测试通过不等同于已验证正在运行的安装包。报告中明确区分源码测试、手动服务验证和桌面包验证。

`ui/` 是单独的 Cargo package，不属于根 crate 的默认 workspace 命令范围。修改其 Rust 源码时单独运行 `cargo fmt --manifest-path ui/Cargo.toml -- --check` 和适用的 `cargo test --manifest-path ui/Cargo.toml`；使用桌面特性构建根 crate 时，`cargo build --features desktop` 会一并编译它。

## 修改与交付

- 优先复用当前 Rust crate 的模式和 helper。不要为历史实现保留无现行需求的兼容路径，也不要增加掩盖错误的兜底分支。
- 不增加自定义工作流门槛、审批检查、状态指纹、manifest 对照或其他与功能无关的自动校验机制。
- 提交前检查 `git diff --check` 和本任务差异，确认没有意外改动、凭据或临时产物。不要清理或回退属于其他任务的变更。
- 最终说明实际修改及运行过的验证命令。未执行的运行时、平台或安装包验证要直接标明。
