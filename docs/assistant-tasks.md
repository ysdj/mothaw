# 助手定时任务

在助手侧栏打开「定时任务」，点击「新建任务」，或让助手起草后点「查看并编辑提示词」。新任务使用当前会话选中的公开模型，执行时由网关自动选择该模型的部署。每个任务独立运行，不带入原会话历史、附件或确认令牌。

填写名称、间隔和任务提示词。例如「每小时检查网关状态和已停用的线路，按供应商汇总，标出需要处理的问题」。提示词可以附上代码供模型分析。Agent 可以查询网关状态、模型、路由和日志，不执行本机命令，也不能更改配置或创建另一项任务。

「试运行」会发起一次真实的模型请求，可能产生费用，不会保存或启用任务。可直接保存并暂停，或保存并启用。服务运行时按间隔调用模型，任务列表显示上次执行时间、最近结果和下次执行时间。错过多个周期时只补跑一次。暂停、编辑或删除后，旧版本的结果不会覆盖新版本。

## 部署托管任务

运维在进程启动前设置 `YOUNG_ROUTER_HOST_TASKS_FILE` 为绝对路径，指向运维提供的只读 JSON 文件。文件在进程生命周期内只加载一次：

```json
{"tasks":[{"id":"lv-media-sync","title":"888api / ePhone 媒体模型同步","interval_minutes":60,"executable":"/opt/lv-jobs/run-media-sync"}]}
```

公开 ID 固定加 `host:` 命名空间，例如 `host:lv-media-sync`。最多 32 项；ID 仅可使用 ASCII 字母、数字、下划线和短横线，间隔范围为 1 至 10080 分钟，executable 必须是绝对路径。程序直接启动 executable，不解释 shell，不传入参数，stdin/stdout/stderr 均关闭，300 秒超时。退出码是受信任的唯一执行摘要；UI 文本也会显示成功、失败、超时或启动错误。脚本可自行调用已部署的 `/opt/young-router/young-router web-password`，并从部署环境读取 `LITELLM_PORT` 和 home 设置。

初次发现的 host job 默认启用并排入一次立即运行。之后按 UTC Unix epoch 对齐的间隔边界调度，错过周期合并为一次运行。同一实例内每个 job 不重叠；standby 实例可以列出 host job，但不能变更或运行。任务状态仅保存在本机运行目录，不参与 WebDAV。定义文件不存在、无效或不可读时，host jobs 禁用并只写通用错误，不打印文件内容或 executable。

已认证的 `/ipc/host/chat/tasks` 支持 `set_enabled`（`id`、`revision`、`enabled`）和 `run_now`（`id`、`revision`）。操作通过现有 scheduler 入队，响应仍为 `{"ok":true,"tasks":[...]}`；revision 冲突返回 409。host rows 有 `kind:"host"`、`queued`、`running` 和可选的 `last_outcome` / `last_exit_code`，不返回 executable、模型或提示词。Assistant 的只读 `list_scheduled_tasks` 仍只返回提示词任务，不能操作 host jobs。

## 本地接口

登录后向 /ipc/host/chat/tasks 提交 JSON。list 列出本机任务。preview 接收 draft，返回 result。save 接收 draft 和 enabled，编辑时另带 id 和 revision。delete 接收 id 和 revision。版本冲突返回 HTTP 409。

任务定义包含 title、model、interval_minutes 和 prompt。名称最多 160 字节，间隔 1 至 10080 分钟，提示词最多 4096 字节。每台设备最多 32 项任务。任务提示词和最近一次结果保存在本机运行目录中。
