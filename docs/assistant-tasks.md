# 助手定时任务

在助手侧栏打开「定时任务」，点击「新建任务」，或让助手起草后点「查看并编辑提示词」。新任务使用当前会话选中的公开模型，执行时由网关自动选择该模型的部署。每个任务独立运行，不带入原会话历史、附件或确认令牌。

填写名称、间隔和任务提示词。例如「每小时查询已配置的 888api 和 ePhone 线路的上游 Grok 目录；逐线路报告完整、部分或失败状态，只有完整目录才能说未找到」。Agent 可以读取已配置供应商的在线模型目录，也可以查询网关状态、本机模型、路由和日志。目录查询不发起模型生成或 Realtime 会话，不接受任意 URL。提示词里的代码只作为分析内容，永不执行；Assistant 任务不能更改配置或创建另一项任务。


读取上游目录的只读工具：`list_upstream_providers` 返回配置中的供应商、可用账户序号和活动路由 ID；`fetch_upstream_models` 一次最多查询八个精确目标，可按 family、exact、substring 或 all 匹配。工具只接受来自配置的供应商/路由/账户选择，不接受 URL；通过保存的供应商凭据查询，不返回密钥。目录声明有后续页或超出结果上限时状态为 partial；认证、网络或目标问题单独标为 failed。只有 complete 结果能支持“完整目录里未找到”。目录列表不证明模型可以生成，也不单独证明某模型是最新版本。若整个 Agent 或网关请求失败，结果显示错误并在 5 分钟后重试；单个目录目标失败时会作为 `failed` 证据返回给 Agent，由报告逐目标列明，不会冒充 complete 或“未找到”。


## 全局 WebDAV 共享

WebDAV 是全局开关，不按单个任务单独选择。开启后，提示词任务定义都放在该 WebDAV 目录的共享定义中；另一台设备约每 30 秒拉取一次，首次出现时默认暂停。点击「编辑共享定义」可修改任务名、模型、间隔或提示词，修改会适用于所有设备；请只与可信设备共用这个目录，不要把密钥写入提示词。

是否启用始终由各设备本地决定：「仅在本机启用」和「仅在本机暂停」不会改变其他设备。修改间隔时各设备从收到新定义起重新计时；更换模型或提示词时清除旧结果。「从所有设备删除」需确认，删除在各设备下一次成功同步后生效。网络中断时沿用同一 WebDAV 目录的本机缓存。多台设备同时启用会各自执行；重复提示仅统计 15 分钟内更新的状态，不是分布式锁。

共享目录中的 `assistant-task-definitions.json` 仅保存定义。首次创建使用 If-None-Match，后续写入需要 WebDAV 服务支持强 ETag 和 If-Match。保存时遇到其他人修改或删除，编辑器会保留草稿并要求核对新版本。各设备用独立的状态文件发布开关和时间，不发布模型输出。设备标识默认在本机生成，部署时可用 `YOUNG_ROUTER_HOST_TASKS_WEBDAV_SOURCE` 指定唯一名称，例如 LV。

## 部署托管任务

运维在进程启动前设置 `YOUNG_ROUTER_HOST_TASKS_FILE` 为绝对路径，指向运维提供的只读 JSON 文件。文件在进程生命周期内只加载一次：

```json
{"tasks":[{"id":"lv-media-sync","title":"888api / ePhone 媒体模型同步","interval_minutes":60,"executable":"/opt/lv-jobs/run-media-sync"}]}
```

公开 ID 固定加 `host:` 命名空间，例如 `host:lv-media-sync`。最多 32 项；ID 仅可使用 ASCII 字母、数字、下划线和短横线，间隔范围为 1 至 10080 分钟，executable 必须是绝对路径。`executable` 可以是有 shebang 的 shell、Python 或其他可执行脚本，进程会直接启动该文件，不拼接 shell 命令、不传参数；需要参数或初始化环境时，用运维提供的小包装脚本。stdin/stdout/stderr 均关闭，300 秒超时，状态只公布退出摘要。LV 的 888api/ePhone 工作就是由 `/opt/lv-jobs/run-media-sync` 包装脚本调用 Python 同步器，从部署环境读取必要配置。脚本和路径只留在执行主机，不通过 WebDAV 共享。

首次发现的 host job 默认启用并排入一次立即运行。之后按 UTC Unix epoch 对齐的间隔边界调度，错过周期合并为一次运行。同一实例内每个 job 不重叠；standby 实例可以列出 host job，但不能变更或运行。执行主机上的本地 UI 显示脚本状态，允许本地操作员暂停、恢复或排队运行一次；其他设备仅展示状态，不获得脚本控制。

已认证的 `/ipc/host/chat/tasks` 支持 `set_enabled`（`id`、`revision`、`enabled`）和 `run_now`（`id`、`revision`）。操作通过现有 scheduler 入队，响应仍为 `{"ok":true,"tasks":[...]}`；revision 冲突返回 409。host rows 有 `kind:"host"`、`queued`、`running` 和可选的 `last_outcome` / `last_exit_code`，不返回 executable、模型或提示词。Assistant 的只读 `list_scheduled_tasks` 仍只返回提示词任务，不能操作 host jobs。

## 本地接口

登录后向 /ipc/host/chat/tasks 提交 JSON。list 列出本机任务、共享定义和设备状态。refresh_shared 主动拉取共享定义。WebDAV 全局启用时，save 和 delete 也走共享定义（等同 save_shared / delete_shared），不需要按任务选择共享；set_local_enabled 仅改变本机，delete_shared 从共享目录删除，两者均需要 id 和 revision。只有新建时可以传 enabled（仅本机生效）。preview 接收 draft，返回 result。save 接收 draft 和 enabled，编辑时另带 id 和 revision。delete 接收 id 和 revision。版本冲突返回 HTTP 409。

任务定义包含 title、model、interval_minutes 和 prompt。名称最多 160 字节，间隔 1 至 10080 分钟，提示词最多 4096 字节。未启用 WebDAV 时每台设备最多 32 项本机提示词任务；共享目录最多 32 项提示词任务。最近一次模型输出仅保存在本机。
