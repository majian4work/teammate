# 设计稿：父子委派（Delegation Tree）

状态：**用户已批准 2026-12-30**（决定见 §11） · 2026-12-30 · 类型：**设计变更**（新增长期 wire 概念：pane 的派生关系），批准后记入 DECISIONS.md，正式文档落为 `docs/design/DELEGATION.md`（英文）。

## 1. 目标与非目标

**目标**：代理在干活时可以派生子 pane 承担子任务，父代理能**结构化地**知道每个子任务的状态并拿回结果，用户在界面上一眼看清"谁派了谁、做到哪"。

**非目标**：
- 不替代 Team。Team 是人编排的长期协作组；委派树是代理在任务中临时产生的上下级关系。
- 不做模板/角色库（herdr 的 templates）。先不做，用的多了再说。
- 不做自动重试、自动拆任务等"智能"编排。编排由代理自己决定，Teammate 只提供可靠的原语。

## 2. 与现有设计的关系（延续为主）

复用现有分派子系统（`docs/design/DISPATCH.md`）：
- 子任务的"开工指令"就是一条普通 `Dispatch`（来源 `Mcp { caller_pane_id = 父 pane }`），沿用其状态机、完成判定（hook `TurnStarted/TurnCompleted`、OSC 133 D）、Mesh 同步、防伪校验、结果自动回灌父 pane。
- `Dispatch.parent_dispatch_id` 已存在，继续用于"子任务里再派活"的链路追溯。

真正**新增**的只有一个概念：**pane 的派生记录（spawn provenance）**。

## 3. 参考：herdr 的做法与取舍

| herdr | Teammate 取舍 |
|---|---|
| `run --parent`（默认=调用方终端）建立父子 | 采用：`tmate_open_pane` 默认父=调用方 pane，`no_parent` 关闭 |
| 默认父进程结束子也结束（`--outlive-parent` 例外） | 采用且更简单：**父结束，子一律跟随结束**（取消未完成分派后关闭），不提供"保留"选项；不想被牵连就用 `no_parent` 开独立 pane |
| `--rm`：父拿到结果后自动删除子 | 采用为 `close_when_done`（默认关） |
| `wait --children any/all`；`any` 也会被"有人给父发消息"唤醒 | 采用：`tmate_await_children(mode=any|all)`；`any` 在子完成/失败/卡住（需要批准）/退出时返回 |
| 自动往父终端打字"note" | 已有：分派结束时向父 pane 下一轮 hook 注入一行摘要（不打断、不敲 PTY）。扩展到"子卡住/子退出" |
| 子"带着开工任务"时，未越过投递前一律算"工作中"；启动时的空闲不算完成 | 采用：完全由开工 Dispatch 的状态决定，`Queued/Sent` 都算进行中 |

herdr 的问题（用户观察）：状态依赖屏幕/聊天推断，沟通混乱。Teammate 的对策：子任务状态**只来自开工 Dispatch 的状态机**，不从聊天里猜；子→父的回报只走结构化通道（分派结果 + hook 注入），Team Chat 不承载委派流量。

## 4. 数据模型

### 4.1 `PaneRecord` 新增字段（`crates/domain`）

```rust
#[serde(default)]
pub spawn: Option<PaneSpawn>,

#[derive(Default, Serialize, Deserialize, ...)]
#[serde(default)]
pub struct PaneSpawn {
    pub parent_pane_id: PaneId,        // 稳定 ID，不用 wX/tY/pZ
    pub parent_node_id: String,        // 父所在节点（跨机）
    pub launch_dispatch_id: Option<String>, // 开工任务；None = 只开 pane 不派活
    pub task_title: String,            // 显示名，默认取任务首行截断
    pub close_when_done: bool,         // 默认 false
    pub depth: u8,                     // 根=0 的子为 1
}
```

- 子任务状态 = `launch_dispatch_id` 对应 Dispatch 的状态（+ pane 自身 `NeedsApproval`/退出）。**不在 pane 上另存一份状态**，避免两处不一致。
- "子列表"不存储，由 `spawn.parent_pane_id` 反查（本地 + Mesh 镜像）。
- 父 pane 结束时子 pane 随之结束（见 §7），不存在"孤儿"子 pane。

### 4.2 "卡住"状态（用户选方案 b）

现状：`Queued/Sent/Running/Undelivered/Done/Failed/Cancelled`，"等用户批准"只体现在 `PaneStatus::NeedsApproval`。
- **方案 a（推荐）**：不加变体。"卡住"由 `PaneStatus::NeedsApproval/WaitingCredential` 表达，`await_children` 同时看两者。理由：枚举新增变体是 N-1 无法反序列化的破坏性变更，能不加就不加。
- 方案 b：加 `Dispatch.blocked_reason: Option<String>`（可选字段，向前兼容），在等待批准时由 owner 填写，恢复后清空。比 a 更直观，成本也低。

→ **采用方案 b**：`Dispatch.blocked_reason: Option<String>`（`#[serde(default)]`），owner 在子 pane 进入 `NeedsApproval/WaitingCredential` 时填写（如 `needs_approval: <tool>`、`waiting_credential`），恢复后清空；不新增 `DispatchStatus` 变体。`await_children(any)` 在 `blocked_reason` 由空变非空时唤醒。

## 5. 协议影响（结论：**不需要升级任何协议版本号**，但必须在打 tag 前合入）

| 层 | 变更 | 兼容性 |
|---|---|---|
| L0 | 无 | — |
| L1 | `ClientRequest::CreatePane` 新增可选 `spawn: Option<PaneSpawnRequest>`（`parent_pane_id`、`task`、`close_when_done`）；`Dispatch` 新增可选 `blocked_reason: Option<String>`；`PaneRecord.spawn` 随现有 pane 事件推送。不新增请求变体，"等子任务"由现有 `AwaitDispatch`（已支持多个 id）实现，"列子任务"由 `ListPanes` 结果过滤 | 纯增可选字段（`#[serde(default)]`） |
| L2 | 无（runner 不感知父子关系；父退出由 `tmated` 观测） | — |
| L3 | 远端开子 pane 走现有 `CreatePane` 转发，带上 `spawn`；`PaneRecord` 复制带上 `spawn`。**新增防伪**：owner 校验 `parent_pane_id` 属于发起的已认证 Mesh 对端（同 `caller_pane_id` 规则），否则 `unauthorized_parent_pane` | 纯增字段 |
| 存储 | 无 schema 变更（pane 以 JSON 存储，新字段落在 payload_json） | — |
| MCP（非 wire，仅工具） | 见 §6 | 工具可自由演进 |

**为什么要赶在 tag 前**：v0.4.0 一旦发布，这些字段就进入 N/N-1 兼容承诺；`PaneRecord` 若被旧节点中继时丢失未知字段，父子关系会在混合版本 Mesh 里丢失。趁现在还没有已发布的 Epoch 1 版本，可以一次性定型并写进 golden 快照。

**顺带检查（同一批定型）**：
1. **已核实：`PaneRecord`、`Dispatch`、`Team`、`Workspace` 等 L3 复制的记录都没有 `#[serde(flatten)] extra`**（仅测试里有一个 flatten 信封样例）。这意味着 v0.4.0 之后任何给这些记录新增的字段，经旧节点中继或旧节点回写时都会被静默剥掉。AGENTS.md §2 要求 L3 用 `extra` 保留未知字段。**这是比委派本身更重要的 tag 前协议定型项**，应单独立项：给所有 L3 复制记录补 `extra: serde_json::Map`（序列化原样带回），并在 FU91 兼容矩阵里加"N-1 中继不丢字段"用例。
2. `docs/design/DISPATCH.md` 的状态名（`Delivered`、`NoSignal`）与代码（`Sent`、`no_completion_signal` 布尔）不一致，tag 前统一文档。

## 6. MCP 工具与 CLI

- `tmate_open_pane` 新增参数：
  - `task`：开工任务文本（给了就自动创建开工 Dispatch，返回 `dispatch_id`）。
  - `parent`：默认调用方 pane；`no_parent: true` 则不建立关系。
  - `close_when_done`：默认 false。
  - 返回：`pane_id`、`addr`、`server_id`、`dispatch_id`。
- 新增 `tmate_await_children`：`mode = any | all`，`timeout_s`（上限 600，与现有一致）。返回每个子的 `pane_id / task_title / status / output_excerpt / blocked`。`any` 只返回调用方**尚未看过**的变化（避免同一完成反复唤醒）；"已看过"仅在该响应确认送达父 agent 后记录，响应丢失则下次调用仍返回同一结果。
- 新增 `tmate_list_children`：列出调用方的子（可选 `recursive`）。
- 现有 `tmate_cancel_dispatch` 用于取消子任务；不注入 Ctrl-C（沿用）。
- CLI：`tmate open --task "..." [--parent <pane>]`，`tmate wait --children any|all`（语义同 MCP；用现有 L1 订阅流唤醒，不轮询、不新增请求）。

## 7. 生命周期与防失控

- 父 pane 退出：递归取消其所有子孙的未完成 Dispatch 并关闭子孙 pane。跨机时由父 owner 发起、子 owner 执行（走现有 owner 转发 + authz，子 owner 校验请求确实来自父 owner）。
- 父 owner 失联（网络抖动、机器离线）时子 pane **继续运行**；重新连上后，子 owner 若发现父 pane 已不存在，再执行上述收尾。不因断网误杀。
- `close_when_done=true`：开工 Dispatch 进入终态**且**父已通过 `await_children`/自动注入拿到**这条开工 Dispatch** 的结果后，自动关闭子 pane（其它 Dispatch 的终态、超时返回、响应尚未生成时都不关）。
- 深度上限 3、每个父同时存活的子上限 8（daemon 常量，超出返回结构化错误 `delegation_limit`）。

## 8. 界面（遵循 DESIGN.md：单一呈现、减法、不新开面板）

- **子 pane 待在它真实的位置**（它所在的 Server/Workspace/Tab），不复制到父下面，避免同一 pane 出现两次。
- **同一个 Workspace 内**：子 Tab 紧跟在父 Tab 之后并缩进一级，形成自然的树形；可折叠。
- **跨 Workspace / 跨机器**：子行尾显示一个小的"↳ 父"标记（悬停显示父地址，点击跳到父）。
- **父行**：存在未完成子任务时显示紧凑计数 `2/3`，点击弹出子任务列表（标题、状态点、所在机器），可跳转；全部完成后计数消失。
- **状态表达**复用现有分派视觉：运行中的顶部呼吸条、侧栏 6px 状态点。卡住（需批准）沿用现有 Attention Flow；失败按 FU90 规则——绑定到具体子行，就地显示，不再弹通知。
- **右键菜单（父行）**：`关闭已完成的子任务`、`取消全部子任务`（危险操作，置底、二次确认）。不在标题栏加按钮。
- 子 Tab 默认标题 = `task_title`。

## 9. 与 Team 的关系

- 子 pane **不会**自动加入 Team。
- Team 成员可以派生子 pane；子任务结果回到该成员，由成员决定是否在 Team Chat 里汇报。
- Team Chat 的 `@mention` 分派仍是 Team 来源的 Dispatch，不形成 pane 父子关系。

## 10. 测试与验收

- 单测：`PaneSpawn` 序列化 golden；防伪（伪造 parent）被拒；深度/数量上限；父退出两种策略；`close_when_done` 时机；`await_children any` 去重。
- 跨机 E2E（Windows 父 → bmg-dev 子）：开子、完成回灌、取消、父退出、子卡住唤醒 any。
- 混合版本：纳入 FU91 兼容矩阵（新父 ↔ 旧 owner 时 `spawn` 被忽略但开 pane 仍成功）。
- 界面：Computer Use 截图验收同 Workspace 缩进、跨机标记、父行计数与弹出列表、`Esc` 关闭、`en/zh-CN`。

## 11. 用户决定（2026-12-30）

1. 父退出，子一律跟随退出；不提供保留选项。
2. 加 `Dispatch.blocked_reason` 可选字段。
3. 深度上限 3、每父同时存活子上限 8。
4. 不急于打 tag：协议定型、MCP/CLI、界面全部完成并验收后再打。

