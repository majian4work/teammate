//! Lightweight English-first localization catalog (`en` default, `zh-CN` supported).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Locale {
    #[default]
    En,
    ZhCn,
}

impl Locale {
    pub fn code(self) -> &'static str {
        match self {
            Locale::En => "en",
            Locale::ZhCn => "zh-CN",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Locale::En => "English",
            Locale::ZhCn => "简体中文",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Locale::En => Locale::ZhCn,
            Locale::ZhCn => Locale::En,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextKey {
    AppTitle,
    NavSessions,
    NavNeedsYou,
    NavPullRequests,
    NavBots,
    NavServers,
    NavSync,
    NavCredentials,
    NavSettings,
    NavSelfImproveDebug,
    TabSelfImprove,
    TabDebug,
    StartSelfImproveAgent,
    NewSelfImproveWorktree,
    SelfImproveEmptyHint,
    ImproveTeammate,
    SelfImproveDebugTitle,
    SelfImproveDebugSubtitle,
    DebugVersionsTitle,
    DebugAgentHooksTitle,
    DebugHookConnected,
    DebugHookSilentWarning,
    DebugHookNone,
    DebugRecentEvents,
    DebugNoEventsYet,
    DebugRefresh,
    DebugRunnersTitle,
    DebugRunnersSubtitle,
    DebugAuditTitle,
    DebugLegacyRunner,
    DebugVtSnapshotReady,
    DebugActionOpenTab,
    NewSession,
    NewTerminal,
    ToggleInspector,
    ByWorkspace,
    ByServer,
    TabFiles,
    TabChanges,
    TabEnv,
    TerminalDrawer,
    SwitchServer,
    RenameSession,
    RenameSessionPlaceholder,
    ResetWorkspaceAutoName,
    WorkspaceNameLockedTooltip,
    LeadTabTooltip,
    ActionUseCurrentFolder,
    CloseSession,
    RemoteVerify,
    AddServer,
    AddMachine,
    SidebarWorkspaces,
    AddWorkspace,
    SshCommandLabel,
    AddAndSetup,
    SaveOnly,
    RescanSshConfig,
    OfflineAndSshMachines,
    FilterSshConfigPlaceholder,
    NoMatchingSshServers,
    SetupServer,
    ActionReconnectServer,
    ConnectingToServer,
    ConnectedToServer,
    ConnectFailed,
    SwitchingToServer,
    SwitchedToServer,
    SwitchServerFailed,
    TabCwdMismatchTooltip,
    ManualSetupAction,
    RetryAction,
    SearchTerminalPlaceholder,
    NoMatches,
    PreviousMatch,
    NextMatch,
    PathAliasesAndVenvs,
    DynamicCredentialsTitle,
    DynamicCredentialsNote,
    CredentialNotDetected,
    DotenvTitle,
    DotenvSaveAndRefresh,
    DotenvEnabledAll,
    DotenvDisabledAll,
    DotenvPerServerLabel,
    DotenvHookLabel,
    TabEnvironment,
    ServerCustomEnvTitle,
    EnvSourceGlobal,
    EnvSourceOverride,
    EnvSourceCustom,
    ActionEdit,
    ActionReset,
    RestartLocalDaemon,
    CustomCredentialsTitle,
    CustomCredentialsNote,
    AutoCheckpointSetting,
    AutoCheckpointOffNote,
    MemorySettingTitle,
    MemorySettingNote,
    HindsightSettingTitle,
    ActionRemember,
    ActionSave,
    ActionAdd,
    ActionRemove,
    LanguageSetting,
    TerminalFontSizeSetting,
    TerminalFontSizeNote,
    LabsSection,
    LabsPrsDesc,
    LabsSyncDesc,
    LabsBotsDesc,
    LabsAgentDiagnostics,
    LabsAgentDiagnosticsDesc,
    NeedsYouJump,
    AgentWaitingApproval,
    AgentCompletedUnread,
    AgentRunningTool,
    UpdatesTitle,
    UpdatesNote,
    UpdateAllAction,
    UpdateNodeAction,
    UpdateSourceAuto,
    UpdateSourceLocal,
    UpdateSourceGithub,
    UpdateStatusUpdating,
    UpdateStatusDone,
    UpdateStatusFailed,
    UpdatesReleaseSectionTitle,
    UpdatesLatestReleaseLabel,
    UpdatesCheckNowAction,
    UpdatesCheckingStatus,
    UpdatesDevSyncSectionTitle,
    UpdatesDevSyncAction,
    UpdatesDevSyncAllAction,
    UpdatesCrossPlatformBadge,
    UpdatesAheadOfReleaseBadge,
    UpdateBadgeUpToDate,
    UpdateBadgeOutdated,
    RestartingDesktopNotice,
    LinkedWorkspaces,
    BrowseFolder,
    WorkingDirectory,
    RecentDirectories,
    ManualFallbackTitle,
    StatusOnline,
    StatusNotInitialized,
    StatusOffline,
    StatusUpgrading,
    ServerLocalAliasSuffix,
    ActionRemoveServer,
    ServerGroupOnline,
    ServerGroupOther,
    ActionSend,
    ActionStop,
    ActionClose,
    ActionCancel,
    ActionCreate,
    ActionCopy,
    ActionRefresh,
    ActionRunNow,
    ActionApprove,
    ActionReject,
    ActionDelete,
    ActionReprobe,
    ActionStartSession,
    ActionAddCustomCred,
    ActionLinkPr,
    ActionSyncPrs,
    HideDraftPrs,
    ActionAddBot,
    ActionGeneratePlan,
    ActionLaunchSelfEvolve,
    ActionSyncMesh,
    ActionPairMesh,
    ActionGenerateJoinToken,
    ActionJoinPeer,
    PairMeshTabInvite,
    PairMeshTabJoin,
    PairMeshInviteHint,
    PairMeshJoinHint,
    PairMeshPeerAddrLabel,
    PairMeshTokenLabel,
    AuditLogTitle,
    AuditLogNote,
    EmptyNoAuditLog,
    TabServerNodes,
    TabServerUpdates,
    TabMemory,
    TabSync,
    TabSettingsGeneral,
    PrStateOpen,
    PrStateDraft,
    PrStateMerged,
    PrStateClosed,
    PrReviewApproved,
    PrReviewChangesRequested,
    PrReviewRequired,
    PrCiPassing,
    PrCiFailing,
    PrCiPending,
    PrCiUnknown,
    PrConflicts,
    ConfirmStopAction,
    ConfirmRemoveAction,
    ConfirmDeleteAction,
    MoreActionsTooltip,
    EmptyNoSessions,
    EmptyNoWorkspaces,
    EmptyNoFiles,
    FilesFilterPlaceholder,
    QuickSwitcherTitle,
    QuickSwitcherPlaceholder,
    QuickSwitcherEmpty,
    CommandPaletteTitle,
    CommandPalettePlaceholder,
    CommandPaletteEmpty,
    QuickSwitcherKindPane,
    QuickSwitcherKindWorkspace,
    QuickSwitcherKindAction,
    QuickSwitcherActionNewTab,
    QuickSwitcherActionCloseTab,
    QuickSwitcherActionRenameWorkspace,
    QuickSwitcherActionSearchTerminal,
    QuickSwitcherActionZoomIn,
    QuickSwitcherActionZoomOut,
    QuickSwitcherActionZoomReset,
    QuickSwitcherActionNextTab,
    QuickSwitcherActionPrevTab,
    QuickSwitcherActionSplitPane,
    QuickSwitcherActionToggleInspector,
    QuickSwitcherActionSwitchLanguage,
    EmptyNoMatchingFiles,
    EmptyNoChanges,
    EmptyNoApprovals,
    EmptyNoPrs,
    EmptyNoBots,
    RoleActive,
    RoleStandby,
    RoleOutdated,
    RoleDiverged,
    ActionSyncActivate,
    ActionUnlink,
    ActionSyncFromActive,
    ActionPromoteActive,
    ResolveDivergenceTitle,
    ResolveDivergenceDesc,
    ReusedSessionDetail,
    PromotedAsActive,
    UnlinkedSession,
    NavTeams,
    TeamsSectionTitle,
    NewTeam,
    TeamChatTitle,
    TeamListEmpty,
    TeamNamePlaceholder,
    TeamChatPlaceholder,
    TeamMembers,
    TeamAddMember,
    TeamKindAgent,
    TeamKindShell,
    TeamCrossServerSync,
    TeamFilterMembersPlaceholder,
    TeamSelectMembersLabel,
    TeamKindHintAny,
    TeamRemoveMember,
    TeamRename,
    TeamDelete,
    TeamDeleteEmpty,
    TeamEmptyBadge,
    TeamEmptyBannerHint,
    TeamConfirmDelete,
    TeamChainApproval,
    TeamChainApprovalTooltip,
    TeamNoMoreWorkspaces,
    TeamAllLiveWorkspaces,
    TeamAuthorYou,
    TeamAuthorSystem,
    TeamNoteBadge,
    TeamHopLimitReached,
    TeamSend,
    TeamDispatchQueued,
    TeamDispatchRunning,
    TeamDispatchDone,
    TeamDispatchFailed,
    TeamDispatchCancelled,
    TeamOpenPane,
    TeamCancelDispatch,
    TeamInterruptAndSend,
    TeamShowOutput,
    TeamHideOutput,
    ThisDeviceBadge,
    RenameServerAction,
    CompatModalTitle,
    CompatModalDesc,
    CompatActionExit,
    CompatActionIgnoreContinue,
    CompatSectionTitle,
    CompatAllClear,
    CompatPeersHeading,
    CompatRunnersHeading,
    CompatForgetPeer,
    CompatTerminateRunner,
    CompatPolicyIgnored,
}

pub fn t(locale: Locale, key: TextKey) -> &'static str {
    match (locale, key) {
        (Locale::En, TextKey::AppTitle) => "Teammate",
        (Locale::ZhCn, TextKey::AppTitle) => "Teammate",

        (Locale::En, TextKey::NavSessions) => "Workspaces",
        (Locale::ZhCn, TextKey::NavSessions) => "工作区",

        (Locale::En, TextKey::NavNeedsYou) => "Needs You",
        (Locale::ZhCn, TextKey::NavNeedsYou) => "待你处理",

        (Locale::En, TextKey::NavPullRequests) => "Pull Requests",
        (Locale::ZhCn, TextKey::NavPullRequests) => "拉取请求 (PR)",

        (Locale::En, TextKey::NavBots) => "Bots & Rules",
        (Locale::ZhCn, TextKey::NavBots) => "自动化 Bot",

        (Locale::En, TextKey::NavServers) => "Servers",
        (Locale::ZhCn, TextKey::NavServers) => "服务器",

        (Locale::En, TextKey::NavSync) => "Memory",
        (Locale::ZhCn, TextKey::NavSync) => "记忆",

        (Locale::En, TextKey::NavCredentials) => "Credentials",
        (Locale::ZhCn, TextKey::NavCredentials) => "凭据管理",

        (Locale::En, TextKey::NavSettings) => "Settings",
        (Locale::ZhCn, TextKey::NavSettings) => "设置",

        (Locale::En, TextKey::NavSelfImproveDebug) => "Self-Improve & Debug",
        (Locale::ZhCn, TextKey::NavSelfImproveDebug) => "自我进化与调试",

        (Locale::En, TextKey::TabSelfImprove) => "Self-Improve",
        (Locale::ZhCn, TextKey::TabSelfImprove) => "自我进化",

        (Locale::En, TextKey::TabDebug) => "Debug",
        (Locale::ZhCn, TextKey::TabDebug) => "调试",

        (Locale::En, TextKey::StartSelfImproveAgent) => "Start Self-Improve Agent",
        (Locale::ZhCn, TextKey::StartSelfImproveAgent) => "启动自我进化 Agent",

        (Locale::En, TextKey::NewSelfImproveWorktree) => "New Worktree",
        (Locale::ZhCn, TextKey::NewSelfImproveWorktree) => "新建隔离 Worktree",

        (Locale::En, TextKey::SelfImproveEmptyHint) => {
            "Starts a local agent inside an isolated self-evolve/<slug> git worktree with AGENTS.md & self-evolve/SKILL.md automatically injected. Describe what you want to improve directly in the terminal."
        }
        (Locale::ZhCn, TextKey::SelfImproveEmptyHint) => {
            "在隔离的 self-evolve/<slug> git worktree 中启动本地 Agent，并自动注入 AGENTS.md 与 self-evolve/SKILL.md 上下文。直接在终端里描述改进需求即可自动修改与验证。"
        }

        (Locale::En, TextKey::ImproveTeammate) => "Improve Teammate",
        (Locale::ZhCn, TextKey::ImproveTeammate) => "改进 Teammate",

        (Locale::En, TextKey::SelfImproveDebugTitle) => "Self-Improve & Debug",
        (Locale::ZhCn, TextKey::SelfImproveDebugTitle) => "自我进化与调试",

        (Locale::En, TextKey::SelfImproveDebugSubtitle) => {
            "In-app Self-Evolve workflow, live component versions, runner diagnostics, and recent events."
        }
        (Locale::ZhCn, TextKey::SelfImproveDebugSubtitle) => {
            "应用内自我进化工作流、各组件实时版本与构建时间、Runner 诊断及最近事件。"
        }

        (Locale::En, TextKey::DebugVersionsTitle) => "Component Versions & Runtime",
        (Locale::ZhCn, TextKey::DebugVersionsTitle) => "组件版本与运行状态",
        (Locale::En, TextKey::DebugAgentHooksTitle) => "Agent Hooks & MCP Health",
        (Locale::ZhCn, TextKey::DebugAgentHooksTitle) => "Agent Hook 与 MCP 运行状态",
        (Locale::En, TextKey::DebugHookConnected) => "Connected",
        (Locale::ZhCn, TextKey::DebugHookConnected) => "已连通",
        (Locale::En, TextKey::DebugHookSilentWarning) => "Silent >30s",
        (Locale::ZhCn, TextKey::DebugHookSilentWarning) => "静默 >30s",
        (Locale::En, TextKey::DebugHookNone) => "No Hooks",
        (Locale::ZhCn, TextKey::DebugHookNone) => "未触发",
        (Locale::En, TextKey::DebugRecentEvents) => "Recent Events (Local, Metadata-Only)",
        (Locale::ZhCn, TextKey::DebugRecentEvents) => "最近事件（仅本地、仅元数据）",
        (Locale::En, TextKey::DebugNoEventsYet) => "No Hook or MCP events recorded yet.",
        (Locale::ZhCn, TextKey::DebugNoEventsYet) => "暂未收到 Hook 或 MCP 事件。",
        (Locale::En, TextKey::DebugRefresh) => "Refresh",
        (Locale::ZhCn, TextKey::DebugRefresh) => "刷新",

        (Locale::En, TextKey::DebugRunnersTitle) => "Live Runners & Tabs",
        (Locale::ZhCn, TextKey::DebugRunnersTitle) => "运行中的 Runner 与 Tab",

        (Locale::En, TextKey::DebugRunnersSubtitle) => {
            "Each tab owns an independent tmate-runner process; legacy runners lack VT snapshots until reopened in a new tab."
        }
        (Locale::ZhCn, TextKey::DebugRunnersSubtitle) => {
            "每个 Tab 对应独立 tmate-runner 进程；旧版 Runner 不支持 VT 屏幕快照，需新开 Tab 才会使用新版。"
        }

        (Locale::En, TextKey::DebugAuditTitle) => "Recent Events & Audit Log",
        (Locale::ZhCn, TextKey::DebugAuditTitle) => "最近事件与审计日志",

        (Locale::En, TextKey::DebugLegacyRunner) => "Legacy Runner (no VT snapshot)",
        (Locale::ZhCn, TextKey::DebugLegacyRunner) => "旧版 Runner（无 VT 快照）",

        (Locale::En, TextKey::DebugVtSnapshotReady) => "VT Snapshot Ready",
        (Locale::ZhCn, TextKey::DebugVtSnapshotReady) => "已启用 VT 快照",

        (Locale::En, TextKey::DebugActionOpenTab) => "Open",
        (Locale::ZhCn, TextKey::DebugActionOpenTab) => "跳转",

        (Locale::En, TextKey::NewSession) => "New workspace",
        (Locale::ZhCn, TextKey::NewSession) => "新建工作区",

        (Locale::En, TextKey::NewTerminal) => "New terminal",
        (Locale::ZhCn, TextKey::NewTerminal) => "新建终端",

        (Locale::En, TextKey::ToggleInspector) => "Toggle inspector panel",
        (Locale::ZhCn, TextKey::ToggleInspector) => "切换检查器面板",

        (Locale::En, TextKey::ByWorkspace) => "By Workspace",
        (Locale::ZhCn, TextKey::ByWorkspace) => "按工作区",

        (Locale::En, TextKey::ByServer) => "By Server",
        (Locale::ZhCn, TextKey::ByServer) => "按服务器",

        (Locale::En, TextKey::TabFiles) => "Files",
        (Locale::ZhCn, TextKey::TabFiles) => "文件",

        (Locale::En, TextKey::TabChanges) => "Changes",
        (Locale::ZhCn, TextKey::TabChanges) => "变更",

        (Locale::En, TextKey::TabEnv) => "Env",
        (Locale::ZhCn, TextKey::TabEnv) => "环境",

        (Locale::En, TextKey::TerminalDrawer) => "Terminal",
        (Locale::ZhCn, TextKey::TerminalDrawer) => "终端",

        (Locale::En, TextKey::SwitchServer) => "Switch Server",
        (Locale::ZhCn, TextKey::SwitchServer) => "切换服务器",

        (Locale::En, TextKey::RenameSession) => "Rename",
        (Locale::ZhCn, TextKey::RenameSession) => "重命名",

        (Locale::En, TextKey::RenameSessionPlaceholder) => "Workspace name",
        (Locale::ZhCn, TextKey::RenameSessionPlaceholder) => "工作区名称",

        (Locale::En, TextKey::ResetWorkspaceAutoName) => "Reset to auto name",
        (Locale::ZhCn, TextKey::ResetWorkspaceAutoName) => "恢复自动命名",

        (Locale::En, TextKey::WorkspaceNameLockedTooltip) => "Custom name locked",
        (Locale::ZhCn, TextKey::WorkspaceNameLockedTooltip) => "自定义名称已锁定",

        (Locale::En, TextKey::LeadTabTooltip) => "Lead tab — its directory sets the Workspace root",
        (Locale::ZhCn, TextKey::LeadTabTooltip) => "主标签 — 其目录决定工作区根目录",

        (Locale::En, TextKey::ActionUseCurrentFolder) => "Use current tab folder",
        (Locale::ZhCn, TextKey::ActionUseCurrentFolder) => "设为当前标签目录",

        (Locale::En, TextKey::CloseSession) => "Close workspace",
        (Locale::ZhCn, TextKey::CloseSession) => "关闭工作区",

        (Locale::En, TextKey::RemoteVerify) => "Remote Verify",
        (Locale::ZhCn, TextKey::RemoteVerify) => "远程验证",

        (Locale::En, TextKey::AddServer) => "Add Server",
        (Locale::ZhCn, TextKey::AddServer) => "添加服务器",

        (Locale::En, TextKey::AddMachine) => "Add Server",
        (Locale::ZhCn, TextKey::AddMachine) => "添加服务器",

        (Locale::En, TextKey::SidebarWorkspaces) => "Workspaces",
        (Locale::ZhCn, TextKey::SidebarWorkspaces) => "工作区",

        (Locale::En, TextKey::AddWorkspace) => "Add workspace",
        (Locale::ZhCn, TextKey::AddWorkspace) => "添加工作区",

        (Locale::En, TextKey::SshCommandLabel) => "SSH command or target",
        (Locale::ZhCn, TextKey::SshCommandLabel) => "SSH 指令或目标主机",

        (Locale::En, TextKey::AddAndSetup) => "Add & Connect",
        (Locale::ZhCn, TextKey::AddAndSetup) => "添加并连接",

        (Locale::En, TextKey::SaveOnly) => "Save only",
        (Locale::ZhCn, TextKey::SaveOnly) => "仅保存",

        (Locale::En, TextKey::RescanSshConfig) => "Rescan ~/.ssh/config",
        (Locale::ZhCn, TextKey::RescanSshConfig) => "重扫 ~/.ssh/config",

        (Locale::En, TextKey::OfflineAndSshMachines) => "SSH Config",
        (Locale::ZhCn, TextKey::OfflineAndSshMachines) => "SSH 配置",

        (Locale::En, TextKey::FilterSshConfigPlaceholder) => "Filter SSH config machines…",
        (Locale::ZhCn, TextKey::FilterSshConfigPlaceholder) => "搜索 SSH 配置机器…",

        (Locale::En, TextKey::NoMatchingSshServers) => "No matching machines.",
        (Locale::ZhCn, TextKey::NoMatchingSshServers) => "没有匹配的机器。",

        (Locale::En, TextKey::SetupServer) => "Connect",
        (Locale::ZhCn, TextKey::SetupServer) => "连接",

        (Locale::En, TextKey::ActionReconnectServer) => "Reconnect",
        (Locale::ZhCn, TextKey::ActionReconnectServer) => "重连",

        (Locale::En, TextKey::ConnectingToServer) => "Connecting to",
        (Locale::ZhCn, TextKey::ConnectingToServer) => "正在连接",

        (Locale::En, TextKey::ConnectedToServer) => "Connected to",
        (Locale::ZhCn, TextKey::ConnectedToServer) => "已连接",

        (Locale::En, TextKey::ConnectFailed) => "Failed to connect",
        (Locale::ZhCn, TextKey::ConnectFailed) => "连接失败",

        (Locale::En, TextKey::SwitchingToServer) => "Switching to",
        (Locale::ZhCn, TextKey::SwitchingToServer) => "正在切换到",

        (Locale::En, TextKey::SwitchedToServer) => "Switched to",
        (Locale::ZhCn, TextKey::SwitchedToServer) => "已切换到",

        (Locale::En, TextKey::SwitchServerFailed) => "Switch failed",
        (Locale::ZhCn, TextKey::SwitchServerFailed) => "切换失败",

        (Locale::En, TextKey::TabCwdMismatchTooltip) => "Directory unavailable on target server",
        (Locale::ZhCn, TextKey::TabCwdMismatchTooltip) => "目标服务器不存在原目录，已回退",

        (Locale::En, TextKey::ManualSetupAction) => "Manual Setup",
        (Locale::ZhCn, TextKey::ManualSetupAction) => "手动操作",

        (Locale::En, TextKey::RetryAction) => "Retry",
        (Locale::ZhCn, TextKey::RetryAction) => "重试",

        (Locale::En, TextKey::SearchTerminalPlaceholder) => "Find in terminal",
        (Locale::ZhCn, TextKey::SearchTerminalPlaceholder) => "搜索终端输出",

        (Locale::En, TextKey::NoMatches) => "No matches",
        (Locale::ZhCn, TextKey::NoMatches) => "无匹配",

        (Locale::En, TextKey::PreviousMatch) => "Previous match",
        (Locale::ZhCn, TextKey::PreviousMatch) => "上一个匹配",

        (Locale::En, TextKey::NextMatch) => "Next match",
        (Locale::ZhCn, TextKey::NextMatch) => "下一个匹配",

        (Locale::En, TextKey::PathAliasesAndVenvs) => "Path Aliases & Local Venvs",
        (Locale::ZhCn, TextKey::PathAliasesAndVenvs) => "本地路径别名与虚拟环境",

        (Locale::En, TextKey::DynamicCredentialsTitle) => "Dynamic / External Credentials",
        (Locale::ZhCn, TextKey::DynamicCredentialsTitle) => "动态 / 外部凭据",

        (Locale::En, TextKey::CredentialNotDetected) => "Not detected",
        (Locale::ZhCn, TextKey::CredentialNotDetected) => "未检测到",

        (Locale::En, TextKey::DynamicCredentialsNote) => {
            "Toggle On/Off and confirmation policy only. Key/token contents are never read or stored."
        }
        (Locale::ZhCn, TextKey::DynamicCredentialsNote) => {
            "仅管理转发开关与确认策略，不读取、不展示、不存储凭据内容。"
        }

        (Locale::En, TextKey::DotenvTitle) => "Environment",
        (Locale::ZhCn, TextKey::DotenvTitle) => "环境变量",

        (Locale::En, TextKey::DotenvSaveAndRefresh) => "Save & Refresh",
        (Locale::ZhCn, TextKey::DotenvSaveAndRefresh) => "保存并刷新",

        (Locale::En, TextKey::DotenvEnabledAll) => "Enabled",
        (Locale::ZhCn, TextKey::DotenvEnabledAll) => "已启用",

        (Locale::En, TextKey::DotenvDisabledAll) => "Disabled (All)",
        (Locale::ZhCn, TextKey::DotenvDisabledAll) => "已全部关闭",

        (Locale::En, TextKey::DotenvPerServerLabel) => "Machines:",
        (Locale::ZhCn, TextKey::DotenvPerServerLabel) => "生效机器：",

        (Locale::En, TextKey::DotenvHookLabel) => "Env Hook",
        (Locale::ZhCn, TextKey::DotenvHookLabel) => "Env 注入",

        (Locale::En, TextKey::TabEnvironment) => "Environment",
        (Locale::ZhCn, TextKey::TabEnvironment) => "环境与凭据",

        (Locale::En, TextKey::ServerCustomEnvTitle) => "Environment",
        (Locale::ZhCn, TextKey::ServerCustomEnvTitle) => "环境变量",

        (Locale::En, TextKey::EnvSourceGlobal) => "Global",
        (Locale::ZhCn, TextKey::EnvSourceGlobal) => "全局",

        (Locale::En, TextKey::EnvSourceOverride) => "Override",
        (Locale::ZhCn, TextKey::EnvSourceOverride) => "已覆盖",

        (Locale::En, TextKey::EnvSourceCustom) => "Custom",
        (Locale::ZhCn, TextKey::EnvSourceCustom) => "自定义",

        (Locale::En, TextKey::ActionEdit) => "Edit",
        (Locale::ZhCn, TextKey::ActionEdit) => "编辑",

        (Locale::En, TextKey::ActionReset) => "Reset",
        (Locale::ZhCn, TextKey::ActionReset) => "还原",

        (Locale::En, TextKey::RestartLocalDaemon) => "Restart Daemon",
        (Locale::ZhCn, TextKey::RestartLocalDaemon) => "重启守护进程",

        (Locale::En, TextKey::CustomCredentialsTitle) => "Custom Forwarded Credentials",
        (Locale::ZhCn, TextKey::CustomCredentialsTitle) => "自定义转发凭据",

        (Locale::En, TextKey::CustomCredentialsNote) => {
            "Add, edit, or delete custom secrets. Plaintext stays on trusted clients; metadata syncs across the Mesh."
        }
        (Locale::ZhCn, TextKey::CustomCredentialsNote) => {
            "支持新增、编辑和删除自定义凭据。明文仅保存在客户端，元数据在 Mesh 内自动同步。"
        }

        (Locale::En, TextKey::AutoCheckpointSetting) => "Background Auto-Checkpointing",
        (Locale::ZhCn, TextKey::AutoCheckpointSetting) => "后台自动同步快照",

        (Locale::En, TextKey::AutoCheckpointOffNote) => {
            "Off by default. Workspace patches transfer on demand when you click Switch server or Remote verify."
        }
        (Locale::ZhCn, TextKey::AutoCheckpointOffNote) => {
            "默认关闭。点击「切换服务器」或「远程验证」时按需打包并同步进行中的补丁。"
        }

        (Locale::En, TextKey::MemorySettingTitle) => "Agent Memory & Hindsight (Optional)",
        (Locale::ZhCn, TextKey::MemorySettingTitle) => "Agent 记忆与 Hindsight（可选）",

        (Locale::En, TextKey::MemorySettingNote) => {
            "Layer 1 built-in SQLite FTS5 + HANDOFF.md works offline with zero dependencies. Enable Layer 2 Hindsight MCP only if you run a Hindsight server."
        }
        (Locale::ZhCn, TextKey::MemorySettingNote) => {
            "第一层内置 SQLite FTS5 与 HANDOFF.md 零依赖离线可用。仅在你自建或使用 Hindsight 服务时再启用第二层 Hindsight MCP。"
        }

        (Locale::En, TextKey::HindsightSettingTitle) => "Enable Hindsight MCP Server Integration",
        (Locale::ZhCn, TextKey::HindsightSettingTitle) => "启用 Hindsight MCP 长期记忆集成",

        (Locale::En, TextKey::ActionRemember) => "Remember",
        (Locale::ZhCn, TextKey::ActionRemember) => "记录",

        (Locale::En, TextKey::ActionSave) => "Save",
        (Locale::ZhCn, TextKey::ActionSave) => "保存",

        (Locale::En, TextKey::ActionAdd) => "Add",
        (Locale::ZhCn, TextKey::ActionAdd) => "添加",

        (Locale::En, TextKey::ActionRemove) => "Remove",
        (Locale::ZhCn, TextKey::ActionRemove) => "移除",

        (Locale::En, TextKey::LanguageSetting) => "Interface Language",
        (Locale::ZhCn, TextKey::LanguageSetting) => "界面语言",

        (Locale::En, TextKey::TerminalFontSizeSetting) => "Terminal Font Size",
        (Locale::ZhCn, TextKey::TerminalFontSizeSetting) => "终端字体大小",

        (Locale::En, TextKey::TerminalFontSizeNote) => {
            "Adjust the embedded terminal font size (takes effect immediately)."
        }
        (Locale::ZhCn, TextKey::TerminalFontSizeNote) => "调整内置终端的字体大小（立即生效）。",

        (Locale::En, TextKey::LabsSection) => "Labs",
        (Locale::ZhCn, TextKey::LabsSection) => "实验室",

        (Locale::En, TextKey::LabsPrsDesc) => {
            "GitHub pull request tracking and workspace linking via gh CLI."
        }
        (Locale::ZhCn, TextKey::LabsPrsDesc) => {
            "通过 gh CLI 同步 GitHub Pull Requests 并关联工作区。"
        }

        (Locale::En, TextKey::LabsSyncDesc) => "Shared local and Hindsight agent memory.",
        (Locale::ZhCn, TextKey::LabsSyncDesc) => "共享本地与 Hindsight Agent 记忆。",

        (Locale::En, TextKey::LabsBotsDesc) => {
            "Scheduled bots and automated rule triggers across workspaces."
        }
        (Locale::ZhCn, TextKey::LabsBotsDesc) => "跨工作区的定时机器人与自动化规则触发。",

        (Locale::En, TextKey::LabsAgentDiagnostics) => "Agent Hook & MCP Diagnostics",
        (Locale::ZhCn, TextKey::LabsAgentDiagnostics) => "Agent Hook 与 MCP 本地诊断",
        (Locale::En, TextKey::LabsAgentDiagnosticsDesc) => {
            "Local-only, metadata-only Hook & MCP health view inside Self-Improve → Debug (off by default)."
        }
        (Locale::ZhCn, TextKey::LabsAgentDiagnosticsDesc) => {
            "在自我进化 → 调试中按需查看本地脱敏的 Hook 与 MCP 运行状态（默认关闭）。"
        }

        (Locale::En, TextKey::NeedsYouJump) => "Needs You",
        (Locale::ZhCn, TextKey::NeedsYouJump) => "待你处理",

        (Locale::En, TextKey::AgentWaitingApproval) => "Waiting for approval",
        (Locale::ZhCn, TextKey::AgentWaitingApproval) => "等待审批",

        (Locale::En, TextKey::AgentCompletedUnread) => "Completed (unread)",
        (Locale::ZhCn, TextKey::AgentCompletedUnread) => "已完成（未读）",

        (Locale::En, TextKey::AgentRunningTool) => "Running",
        (Locale::ZhCn, TextKey::AgentRunningTool) => "运行中",

        (Locale::En, TextKey::UpdatesTitle) => "Component Updates",
        (Locale::ZhCn, TextKey::UpdatesTitle) => "组件更新",

        (Locale::En, TextKey::UpdatesNote) => {
            "Same-platform nodes transfer binaries directly over mTLS Mesh; cross-platform nodes use GitHub Release."
        }
        (Locale::ZhCn, TextKey::UpdatesNote) => {
            "同系统架构节点优先通过自身 mTLS Mesh 网络传输二进制，跨架构或按需走 GitHub Release。"
        }

        (Locale::En, TextKey::UpdateAllAction) => "Update All",
        (Locale::ZhCn, TextKey::UpdateAllAction) => "一键更新全部",

        (Locale::En, TextKey::UpdateNodeAction) => "Update",
        (Locale::ZhCn, TextKey::UpdateNodeAction) => "更新",

        (Locale::En, TextKey::UpdateSourceAuto) => "Auto (Mesh / Release)",
        (Locale::ZhCn, TextKey::UpdateSourceAuto) => "自动（同架构 Mesh）",

        (Locale::En, TextKey::UpdateSourceLocal) => "Local Mesh Copy",
        (Locale::ZhCn, TextKey::UpdateSourceLocal) => "本地 Mesh 分发",

        (Locale::En, TextKey::UpdateSourceGithub) => "GitHub Release",
        (Locale::ZhCn, TextKey::UpdateSourceGithub) => "GitHub Release",

        (Locale::En, TextKey::UpdateStatusUpdating) => "Updating…",
        (Locale::ZhCn, TextKey::UpdateStatusUpdating) => "更新中…",
        (Locale::En, TextKey::UpdatesReleaseSectionTitle) => "Release Updates",
        (Locale::ZhCn, TextKey::UpdatesReleaseSectionTitle) => "正式版更新",
        (Locale::En, TextKey::UpdatesLatestReleaseLabel) => "Latest GitHub Release",
        (Locale::ZhCn, TextKey::UpdatesLatestReleaseLabel) => "GitHub 最新正式版",
        (Locale::En, TextKey::UpdatesCheckNowAction) => "Check for Updates",
        (Locale::ZhCn, TextKey::UpdatesCheckNowAction) => "检查更新",
        (Locale::En, TextKey::UpdatesCheckingStatus) => "Checking…",
        (Locale::ZhCn, TextKey::UpdatesCheckingStatus) => "检查中…",
        (Locale::En, TextKey::UpdatesDevSyncSectionTitle) => "Dev Build Sync (Local)",
        (Locale::ZhCn, TextKey::UpdatesDevSyncSectionTitle) => "开发版同步（本地构建）",
        (Locale::En, TextKey::UpdatesDevSyncAction) => "Sync Build",
        (Locale::ZhCn, TextKey::UpdatesDevSyncAction) => "同步构建",
        (Locale::En, TextKey::UpdatesDevSyncAllAction) => "Sync All Compatible",
        (Locale::ZhCn, TextKey::UpdatesDevSyncAllAction) => "同步同平台节点",
        (Locale::En, TextKey::UpdatesCrossPlatformBadge) => "Cross-platform",
        (Locale::ZhCn, TextKey::UpdatesCrossPlatformBadge) => "跨平台",
        (Locale::En, TextKey::UpdatesAheadOfReleaseBadge) => "Dev build",
        (Locale::ZhCn, TextKey::UpdatesAheadOfReleaseBadge) => "开发版",

        (Locale::En, TextKey::UpdateStatusDone) => "Updated",
        (Locale::ZhCn, TextKey::UpdateStatusDone) => "已更新",

        (Locale::En, TextKey::UpdateStatusFailed) => "Failed",
        (Locale::ZhCn, TextKey::UpdateStatusFailed) => "失败",

        (Locale::En, TextKey::UpdateBadgeUpToDate) => "Up to date",
        (Locale::ZhCn, TextKey::UpdateBadgeUpToDate) => "已是最新",

        (Locale::En, TextKey::UpdateBadgeOutdated) => "Update available",
        (Locale::ZhCn, TextKey::UpdateBadgeOutdated) => "有更新",

        (Locale::En, TextKey::RestartingDesktopNotice) => "Restarting Teammate Desktop…",
        (Locale::ZhCn, TextKey::RestartingDesktopNotice) => "正在重启 Teammate Desktop…",

        (Locale::En, TextKey::LinkedWorkspaces) => "Linked Workspaces",
        (Locale::ZhCn, TextKey::LinkedWorkspaces) => "跨机关联工作区",

        (Locale::En, TextKey::BrowseFolder) => "Browse",
        (Locale::ZhCn, TextKey::BrowseFolder) => "选择文件夹",

        (Locale::En, TextKey::WorkingDirectory) => "Working Directory",
        (Locale::ZhCn, TextKey::WorkingDirectory) => "工作目录",

        (Locale::En, TextKey::RecentDirectories) => "Recent directories",
        (Locale::ZhCn, TextKey::RecentDirectories) => "常用 / 最近目录",

        (Locale::En, TextKey::ManualFallbackTitle) => {
            "Automatic GitHub Releases download failed — Manual setup commands"
        }
        (Locale::ZhCn, TextKey::ManualFallbackTitle) => {
            "自动从 GitHub Releases 下载失败 — 请使用以下手动安装指令"
        }

        (Locale::En, TextKey::StatusOnline) => "Online",
        (Locale::ZhCn, TextKey::StatusOnline) => "在线",

        (Locale::En, TextKey::StatusNotInitialized) => "Not initialized",
        (Locale::ZhCn, TextKey::StatusNotInitialized) => "未初始化",

        (Locale::En, TextKey::StatusOffline) => "Offline",
        (Locale::ZhCn, TextKey::StatusOffline) => "离线",

        (Locale::En, TextKey::StatusUpgrading) => "Upgrading",
        (Locale::ZhCn, TextKey::StatusUpgrading) => "升级中",

        (Locale::En, TextKey::ServerLocalAliasSuffix) => "(local)",
        (Locale::ZhCn, TextKey::ServerLocalAliasSuffix) => "（本机）",

        (Locale::En, TextKey::ActionRemoveServer) => "Remove",
        (Locale::ZhCn, TextKey::ActionRemoveServer) => "移除",

        (Locale::En, TextKey::ServerGroupOnline) => "Online",
        (Locale::ZhCn, TextKey::ServerGroupOnline) => "在线",

        (Locale::En, TextKey::ServerGroupOther) => "Not Online",
        (Locale::ZhCn, TextKey::ServerGroupOther) => "未在线",

        (Locale::En, TextKey::ActionSend) => "Send",
        (Locale::ZhCn, TextKey::ActionSend) => "发送",

        (Locale::En, TextKey::ActionStop) => "Stop",
        (Locale::ZhCn, TextKey::ActionStop) => "停止",

        (Locale::En, TextKey::ActionClose) => "Close",
        (Locale::ZhCn, TextKey::ActionClose) => "关闭",

        (Locale::En, TextKey::ActionCancel) => "Cancel",
        (Locale::ZhCn, TextKey::ActionCancel) => "取消",
        (Locale::En, TextKey::ActionCreate) => "Create",
        (Locale::ZhCn, TextKey::ActionCreate) => "创建",

        (Locale::En, TextKey::ActionCopy) => "Copy",
        (Locale::ZhCn, TextKey::ActionCopy) => "复制",

        (Locale::En, TextKey::ActionRefresh) => "Refresh",
        (Locale::ZhCn, TextKey::ActionRefresh) => "刷新",

        (Locale::En, TextKey::ActionRunNow) => "Run now",
        (Locale::ZhCn, TextKey::ActionRunNow) => "立即运行",

        (Locale::En, TextKey::ActionApprove) => "Approve",
        (Locale::ZhCn, TextKey::ActionApprove) => "批准",

        (Locale::En, TextKey::ActionReject) => "Reject",
        (Locale::ZhCn, TextKey::ActionReject) => "拒绝",

        (Locale::En, TextKey::ActionDelete) => "Delete",
        (Locale::ZhCn, TextKey::ActionDelete) => "删除",

        (Locale::En, TextKey::ActionReprobe) => "Re-probe",
        (Locale::ZhCn, TextKey::ActionReprobe) => "重新探测",

        (Locale::En, TextKey::ActionStartSession) => "Open workspace",
        (Locale::ZhCn, TextKey::ActionStartSession) => "打开工作区",

        (Locale::En, TextKey::ActionAddCustomCred) => "Add credential",
        (Locale::ZhCn, TextKey::ActionAddCustomCred) => "新增凭据",

        (Locale::En, TextKey::ActionLinkPr) => "Link PR",
        (Locale::ZhCn, TextKey::ActionLinkPr) => "关联 PR",

        (Locale::En, TextKey::ActionSyncPrs) => "Sync from GitHub (gh)",
        (Locale::ZhCn, TextKey::ActionSyncPrs) => "从 GitHub (gh) 同步",

        (Locale::En, TextKey::HideDraftPrs) => "Hide Drafts",
        (Locale::ZhCn, TextKey::HideDraftPrs) => "隐藏草稿",

        (Locale::En, TextKey::ActionAddBot) => "Add rule (Paused)",
        (Locale::ZhCn, TextKey::ActionAddBot) => "新增规则（默认暂停）",

        (Locale::En, TextKey::ActionGeneratePlan) => "Plan Self-Evolve",
        (Locale::ZhCn, TextKey::ActionGeneratePlan) => "生成自我改进计划",

        (Locale::En, TextKey::ActionLaunchSelfEvolve) => "Create Worktree & Launch",
        (Locale::ZhCn, TextKey::ActionLaunchSelfEvolve) => "创建隔离 Worktree 并启动",

        (Locale::En, TextKey::ActionSyncMesh) => "Sync Mesh",
        (Locale::ZhCn, TextKey::ActionSyncMesh) => "同步 Mesh",

        (Locale::En, TextKey::ActionPairMesh) => "Pair / Join Mesh",
        (Locale::ZhCn, TextKey::ActionPairMesh) => "配对 / 加入 Mesh",

        (Locale::En, TextKey::ActionGenerateJoinToken) => "Generate token",
        (Locale::ZhCn, TextKey::ActionGenerateJoinToken) => "生成令牌",

        (Locale::En, TextKey::ActionJoinPeer) => "Join",
        (Locale::ZhCn, TextKey::ActionJoinPeer) => "加入",

        (Locale::En, TextKey::PairMeshTabInvite) => "Invite others",
        (Locale::ZhCn, TextKey::PairMeshTabInvite) => "邀请其他机器",

        (Locale::En, TextKey::PairMeshTabJoin) => "Join others",
        (Locale::ZhCn, TextKey::PairMeshTabJoin) => "加入其他机器",

        (Locale::En, TextKey::PairMeshInviteHint) => {
            "Generate a one-time token and run or paste it on the other machine."
        }
        (Locale::ZhCn, TextKey::PairMeshInviteHint) => {
            "生成一次性令牌，在另一台机器上运行或粘贴即可加入。"
        }

        (Locale::En, TextKey::PairMeshJoinHint) => {
            "Enter the address and one-time token from the other machine."
        }
        (Locale::ZhCn, TextKey::PairMeshJoinHint) => "输入另一台机器的地址和一次性令牌。",

        (Locale::En, TextKey::PairMeshPeerAddrLabel) => "Peer Mesh Address (host:port)",
        (Locale::ZhCn, TextKey::PairMeshPeerAddrLabel) => "对端 Mesh 地址 (host:port)",

        (Locale::En, TextKey::PairMeshTokenLabel) => "One-time Join Token",
        (Locale::ZhCn, TextKey::PairMeshTokenLabel) => "一次性配对令牌",

        (Locale::En, TextKey::AuditLogTitle) => "Security Audit Log",
        (Locale::ZhCn, TextKey::AuditLogTitle) => "安全审计日志",

        (Locale::En, TextKey::AuditLogNote) => {
            "Immutable record of credential toggles, Mesh zero-plaintext relays, and Needs You approval decisions (zero secret material logged)."
        }
        (Locale::ZhCn, TextKey::AuditLogNote) => {
            "记录凭据开关、跨机器零明文代理转发及待你审批决策（绝不记录任何明文密钥）。"
        }

        (Locale::En, TextKey::EmptyNoAuditLog) => "No matching audit entries recorded yet.",
        (Locale::ZhCn, TextKey::EmptyNoAuditLog) => "暂无匹配的审计日志记录。",

        (Locale::En, TextKey::TabServerNodes) => "Nodes",
        (Locale::ZhCn, TextKey::TabServerNodes) => "节点列表",

        (Locale::En, TextKey::TabServerUpdates) => "Version",
        (Locale::ZhCn, TextKey::TabServerUpdates) => "版本",

        (Locale::En, TextKey::TabMemory) => "Memory",
        (Locale::ZhCn, TextKey::TabMemory) => "记忆",

        (Locale::En, TextKey::TabSync) => "Sync",
        (Locale::ZhCn, TextKey::TabSync) => "同步",

        (Locale::En, TextKey::TabSettingsGeneral) => "General",
        (Locale::ZhCn, TextKey::TabSettingsGeneral) => "常规",

        (Locale::En, TextKey::PrStateOpen) => "Open",
        (Locale::ZhCn, TextKey::PrStateOpen) => "开放",
        (Locale::En, TextKey::PrStateDraft) => "Draft",
        (Locale::ZhCn, TextKey::PrStateDraft) => "草稿",
        (Locale::En, TextKey::PrStateMerged) => "Merged",
        (Locale::ZhCn, TextKey::PrStateMerged) => "已合并",
        (Locale::En, TextKey::PrStateClosed) => "Closed",
        (Locale::ZhCn, TextKey::PrStateClosed) => "已关闭",

        (Locale::En, TextKey::PrReviewApproved) => "Approved",
        (Locale::ZhCn, TextKey::PrReviewApproved) => "已批准",
        (Locale::En, TextKey::PrReviewChangesRequested) => "Changes requested",
        (Locale::ZhCn, TextKey::PrReviewChangesRequested) => "需修改",
        (Locale::En, TextKey::PrReviewRequired) => "Review required",
        (Locale::ZhCn, TextKey::PrReviewRequired) => "待审查",

        (Locale::En, TextKey::PrCiPassing) => "CI passing",
        (Locale::ZhCn, TextKey::PrCiPassing) => "CI 通过",
        (Locale::En, TextKey::PrCiFailing) => "CI failing",
        (Locale::ZhCn, TextKey::PrCiFailing) => "CI 失败",
        (Locale::En, TextKey::PrCiPending) => "CI pending",
        (Locale::ZhCn, TextKey::PrCiPending) => "CI 运行中",
        (Locale::En, TextKey::PrCiUnknown) => "CI unknown",
        (Locale::ZhCn, TextKey::PrCiUnknown) => "CI 未知",
        (Locale::En, TextKey::PrConflicts) => "Conflicts",
        (Locale::ZhCn, TextKey::PrConflicts) => "有冲突",

        (Locale::En, TextKey::ConfirmStopAction) => "Confirm stop",
        (Locale::ZhCn, TextKey::ConfirmStopAction) => "确认停止",
        (Locale::En, TextKey::ConfirmRemoveAction) => "Confirm remove",
        (Locale::ZhCn, TextKey::ConfirmRemoveAction) => "确认移除",
        (Locale::En, TextKey::ConfirmDeleteAction) => "Confirm delete",
        (Locale::ZhCn, TextKey::ConfirmDeleteAction) => "确认删除",
        (Locale::En, TextKey::MoreActionsTooltip) => "More actions",
        (Locale::ZhCn, TextKey::MoreActionsTooltip) => "更多操作",

        (Locale::En, TextKey::EmptyNoSessions) => {
            "No workspaces yet. Click New workspace to launch a persistent Login Shell or live-probed Agent."
        }
        (Locale::ZhCn, TextKey::EmptyNoSessions) => {
            "暂无工作区。点击「新建工作区」启动持久化 Login Shell 或已探测到的 Agent。"
        }

        (Locale::En, TextKey::EmptyNoWorkspaces) => {
            "No workspaces registered yet. Open a workspace to register it."
        }
        (Locale::ZhCn, TextKey::EmptyNoWorkspaces) => "暂无已注册工作区，打开工作区后会自动记录。",

        (Locale::En, TextKey::EmptyNoFiles) => "No workspace files listed yet.",
        (Locale::ZhCn, TextKey::EmptyNoFiles) => "当前目录暂无可展示的文件。",

        (Locale::En, TextKey::FilesFilterPlaceholder) => "Filter files… (Enter to open)",
        (Locale::ZhCn, TextKey::FilesFilterPlaceholder) => "模糊筛选文件…（回车打开）",
        (Locale::En, TextKey::QuickSwitcherTitle) => "Quick Switcher",
        (Locale::ZhCn, TextKey::QuickSwitcherTitle) => "快速切换",
        (Locale::En, TextKey::QuickSwitcherPlaceholder) => {
            "Jump to pane or workspace… (type '>' for commands)"
        }
        (Locale::ZhCn, TextKey::QuickSwitcherPlaceholder) => {
            "搜索终端或工作区…（输入 '>' 切换命令面板）"
        }
        (Locale::En, TextKey::QuickSwitcherEmpty) => "No matching panes or workspaces.",
        (Locale::ZhCn, TextKey::QuickSwitcherEmpty) => "未找到匹配的终端或工作区。",
        (Locale::En, TextKey::CommandPaletteTitle) => "Command Palette",
        (Locale::ZhCn, TextKey::CommandPaletteTitle) => "命令面板",
        (Locale::En, TextKey::CommandPalettePlaceholder) => "Type a command… (↑/↓ Enter)",
        (Locale::ZhCn, TextKey::CommandPalettePlaceholder) => {
            "输入命令关键词…（↑/↓ 选择，回车执行）"
        }
        (Locale::En, TextKey::CommandPaletteEmpty) => "No matching commands.",
        (Locale::ZhCn, TextKey::CommandPaletteEmpty) => "未找到匹配的命令。",
        (Locale::En, TextKey::QuickSwitcherKindPane) => "Pane",
        (Locale::ZhCn, TextKey::QuickSwitcherKindPane) => "终端",
        (Locale::En, TextKey::QuickSwitcherKindWorkspace) => "Workspace",
        (Locale::ZhCn, TextKey::QuickSwitcherKindWorkspace) => "工作区",
        (Locale::En, TextKey::QuickSwitcherKindAction) => "Action",
        (Locale::ZhCn, TextKey::QuickSwitcherKindAction) => "命令",
        (Locale::En, TextKey::QuickSwitcherActionNewTab) => "New Terminal Tab",
        (Locale::ZhCn, TextKey::QuickSwitcherActionNewTab) => "新建终端标签页",
        (Locale::En, TextKey::QuickSwitcherActionCloseTab) => "Close Active Terminal Tab",
        (Locale::ZhCn, TextKey::QuickSwitcherActionCloseTab) => "关闭当前终端标签页",
        (Locale::En, TextKey::QuickSwitcherActionRenameWorkspace) => "Rename Workspace",
        (Locale::ZhCn, TextKey::QuickSwitcherActionRenameWorkspace) => "重命名工作区",
        (Locale::En, TextKey::QuickSwitcherActionSearchTerminal) => "Search Terminal Output",
        (Locale::ZhCn, TextKey::QuickSwitcherActionSearchTerminal) => "搜索终端输出",
        (Locale::En, TextKey::QuickSwitcherActionZoomIn) => "Terminal: Increase Font Size",
        (Locale::ZhCn, TextKey::QuickSwitcherActionZoomIn) => "终端：放大字号",
        (Locale::En, TextKey::QuickSwitcherActionZoomOut) => "Terminal: Decrease Font Size",
        (Locale::ZhCn, TextKey::QuickSwitcherActionZoomOut) => "终端：缩小字号",
        (Locale::En, TextKey::QuickSwitcherActionZoomReset) => "Terminal: Reset Font Size",
        (Locale::ZhCn, TextKey::QuickSwitcherActionZoomReset) => "终端：重置字号",
        (Locale::En, TextKey::QuickSwitcherActionNextTab) => "Next Terminal Tab",
        (Locale::ZhCn, TextKey::QuickSwitcherActionNextTab) => "切换到下一个标签页",
        (Locale::En, TextKey::QuickSwitcherActionPrevTab) => "Previous Terminal Tab",
        (Locale::ZhCn, TextKey::QuickSwitcherActionPrevTab) => "切换到上一个标签页",
        (Locale::En, TextKey::QuickSwitcherActionSplitPane) => "Split Active Pane",
        (Locale::ZhCn, TextKey::QuickSwitcherActionSplitPane) => "水平拆分当前终端",
        (Locale::En, TextKey::QuickSwitcherActionToggleInspector) => "Toggle Right Inspector",
        (Locale::ZhCn, TextKey::QuickSwitcherActionToggleInspector) => "展开/收起右侧面板",
        (Locale::En, TextKey::QuickSwitcherActionSwitchLanguage) => "Switch Language (EN / 中文)",
        (Locale::ZhCn, TextKey::QuickSwitcherActionSwitchLanguage) => "切换界面语言（中文 / EN）",

        (Locale::En, TextKey::EmptyNoMatchingFiles) => "No matching files.",
        (Locale::ZhCn, TextKey::EmptyNoMatchingFiles) => "没有匹配的文件。",

        (Locale::En, TextKey::EmptyNoChanges) => "Working tree clean across workspace repos.",
        (Locale::ZhCn, TextKey::EmptyNoChanges) => "工作区下各仓库均无未提交变更。",

        (Locale::En, TextKey::EmptyNoApprovals) => {
            "All clear — no pending approvals across the Mesh."
        }
        (Locale::ZhCn, TextKey::EmptyNoApprovals) => "全部已处理 — Mesh 中暂无待你审批项。",

        (Locale::En, TextKey::EmptyNoPrs) => {
            "No Pull Requests tracked yet. Agent PRs appear automatically grouped by GitHub Repo."
        }
        (Locale::ZhCn, TextKey::EmptyNoPrs) => {
            "暂未关联 Pull Request。Agent 创建的 PR 会自动按 GitHub 仓库分组展示。"
        }

        (Locale::En, TextKey::EmptyNoBots) => {
            "No Bot rules configured yet. New rules start paused so you can test with Run now."
        }
        (Locale::ZhCn, TextKey::EmptyNoBots) => {
            "暂无 Bot 规则。新增规则默认暂停，方便先通过「立即运行」验证。"
        }

        (Locale::En, TextKey::RoleActive) => "Active",
        (Locale::ZhCn, TextKey::RoleActive) => "主写",

        (Locale::En, TextKey::RoleStandby) => "Standby",
        (Locale::ZhCn, TextKey::RoleStandby) => "待命",

        (Locale::En, TextKey::RoleOutdated) => "Outdated",
        (Locale::ZhCn, TextKey::RoleOutdated) => "待同步",

        (Locale::En, TextKey::RoleDiverged) => "Diverged",
        (Locale::ZhCn, TextKey::RoleDiverged) => "已分叉",

        (Locale::En, TextKey::ActionSyncActivate) => "Sync & Activate",
        (Locale::ZhCn, TextKey::ActionSyncActivate) => "同步并激活",

        (Locale::En, TextKey::ActionUnlink) => "Unlink",
        (Locale::ZhCn, TextKey::ActionUnlink) => "解除关联",

        (Locale::En, TextKey::ActionSyncFromActive) => "Sync from Active",
        (Locale::ZhCn, TextKey::ActionSyncFromActive) => "从主端同步",

        (Locale::En, TextKey::ActionPromoteActive) => "Promote as Active",
        (Locale::ZhCn, TextKey::ActionPromoteActive) => "设为主写端",

        (Locale::En, TextKey::ResolveDivergenceTitle) => "Resolve Diverged Workspace",
        (Locale::ZhCn, TextKey::ResolveDivergenceTitle) => "处理已分叉的关联工作区",

        (Locale::En, TextKey::ResolveDivergenceDesc) => {
            "This standby workspace has local activity while another server is Active. Choose how to proceed:"
        }
        (Locale::ZhCn, TextKey::ResolveDivergenceDesc) => {
            "该待命工作区在另一台主写端工作期间产生了本地操作，请选择处理方式："
        }

        (Locale::En, TextKey::ReusedSessionDetail) => "reused workspace",
        (Locale::ZhCn, TextKey::ReusedSessionDetail) => "复用已有工作区",

        (Locale::En, TextKey::PromotedAsActive) => "Promoted as Active",
        (Locale::ZhCn, TextKey::PromotedAsActive) => "已设为主写端",

        (Locale::En, TextKey::UnlinkedSession) => "Unlinked from Team",
        (Locale::ZhCn, TextKey::UnlinkedSession) => "已移出团队",

        (Locale::En, TextKey::NavTeams) => "Teams",
        (Locale::ZhCn, TextKey::NavTeams) => "团队",

        (Locale::En, TextKey::TeamsSectionTitle) => "Teams",
        (Locale::ZhCn, TextKey::TeamsSectionTitle) => "团队",

        (Locale::En, TextKey::NewTeam) => "New Team",
        (Locale::ZhCn, TextKey::NewTeam) => "新建团队",

        (Locale::En, TextKey::TeamChatTitle) => "Team Chat",
        (Locale::ZhCn, TextKey::TeamChatTitle) => "团队群聊",

        (Locale::En, TextKey::TeamListEmpty) => {
            "No teams yet. Create a team to coordinate workspaces across your Mesh."
        }
        (Locale::ZhCn, TextKey::TeamListEmpty) => "暂无团队。创建一个团队来跨机器协同多个工作区。",

        (Locale::En, TextKey::TeamNamePlaceholder) => "Team name (e.g. payments-v2)",
        (Locale::ZhCn, TextKey::TeamNamePlaceholder) => "团队名称（例如 payments-v2）",

        (Locale::En, TextKey::TeamChatPlaceholder) => {
            "Type @all or @member to dispatch prompts to workspaces across your Mesh."
        }
        (Locale::ZhCn, TextKey::TeamChatPlaceholder) => {
            "输入 @all 或 @成员名，即可跨机器向对应工作区派发指令。"
        }

        (Locale::En, TextKey::TeamMembers) => "Members",
        (Locale::ZhCn, TextKey::TeamMembers) => "成员",

        (Locale::En, TextKey::TeamAddMember) => "Add Member",
        (Locale::ZhCn, TextKey::TeamAddMember) => "添加成员",
        (Locale::En, TextKey::TeamKindAgent) => "Agent Team",
        (Locale::ZhCn, TextKey::TeamKindAgent) => "Agent 团队",
        (Locale::En, TextKey::TeamKindShell) => "Shell Team",
        (Locale::ZhCn, TextKey::TeamKindShell) => "Shell 团队",
        (Locale::En, TextKey::TeamCrossServerSync) => "Synced",
        (Locale::ZhCn, TextKey::TeamCrossServerSync) => "跨机同步",
        (Locale::En, TextKey::TeamFilterMembersPlaceholder) => {
            "Filter panes by server, workspace, or agent..."
        }
        (Locale::ZhCn, TextKey::TeamFilterMembersPlaceholder) => {
            "按服务器、工作区或 Agent 搜索 Pane..."
        }
        (Locale::En, TextKey::TeamSelectMembersLabel) => "Select Members",
        (Locale::ZhCn, TextKey::TeamSelectMembersLabel) => "选择成员",
        (Locale::En, TextKey::TeamKindHintAny) => "Select at least 2 panes",
        (Locale::ZhCn, TextKey::TeamKindHintAny) => "至少选择 2 个成员",

        (Locale::En, TextKey::TeamRemoveMember) => "Remove",
        (Locale::ZhCn, TextKey::TeamRemoveMember) => "移除",

        (Locale::En, TextKey::TeamRename) => "Rename Team",
        (Locale::ZhCn, TextKey::TeamRename) => "重命名团队",

        (Locale::En, TextKey::TeamDelete) => "Delete Team",
        (Locale::ZhCn, TextKey::TeamDelete) => "删除团队",
        (Locale::En, TextKey::TeamDeleteEmpty) => "Delete Empty Team",
        (Locale::ZhCn, TextKey::TeamDeleteEmpty) => "删除空团队",
        (Locale::En, TextKey::TeamEmptyBadge) => "Empty",
        (Locale::ZhCn, TextKey::TeamEmptyBadge) => "空",
        (Locale::En, TextKey::TeamEmptyBannerHint) => {
            "No members left in this team. Chat history is preserved."
        }
        (Locale::ZhCn, TextKey::TeamEmptyBannerHint) => "该团队当前没有成员，历史聊天记录仍保留。",

        (Locale::En, TextKey::TeamConfirmDelete) => "Confirm Delete",
        (Locale::ZhCn, TextKey::TeamConfirmDelete) => "确认删除",

        (Locale::En, TextKey::TeamChainApproval) => "Chain Approval",
        (Locale::ZhCn, TextKey::TeamChainApproval) => "链式审批",

        (Locale::En, TextKey::TeamChainApprovalTooltip) => {
            "Require Needs You approval before multi-hop agent-to-agent @mention dispatches run"
        }
        (Locale::ZhCn, TextKey::TeamChainApprovalTooltip) => {
            "开启后，多跳 Agent 间 @mention 派发需先在「待你处理」中审批通过"
        }

        (Locale::En, TextKey::TeamNoMoreWorkspaces) => "No matching active panes available.",
        (Locale::ZhCn, TextKey::TeamNoMoreWorkspaces) => "没有更多可添加的同类型活跃 Pane。",

        (Locale::En, TextKey::TeamAllLiveWorkspaces) => "All live workspaces",
        (Locale::ZhCn, TextKey::TeamAllLiveWorkspaces) => "所有在线工作区",

        (Locale::En, TextKey::TeamAuthorYou) => "You",
        (Locale::ZhCn, TextKey::TeamAuthorYou) => "我",

        (Locale::En, TextKey::TeamAuthorSystem) => "System",
        (Locale::ZhCn, TextKey::TeamAuthorSystem) => "系统",

        (Locale::En, TextKey::TeamNoteBadge) => "Note",
        (Locale::ZhCn, TextKey::TeamNoteBadge) => "备注",

        (Locale::En, TextKey::TeamHopLimitReached) => "Hop limit reached",
        (Locale::ZhCn, TextKey::TeamHopLimitReached) => "已达转发上限",

        (Locale::En, TextKey::TeamSend) => "Send",
        (Locale::ZhCn, TextKey::TeamSend) => "发送",

        (Locale::En, TextKey::TeamDispatchQueued) => "Queued",
        (Locale::ZhCn, TextKey::TeamDispatchQueued) => "排队中",

        (Locale::En, TextKey::TeamDispatchRunning) => "Running",
        (Locale::ZhCn, TextKey::TeamDispatchRunning) => "执行中",

        (Locale::En, TextKey::TeamDispatchDone) => "Done",
        (Locale::ZhCn, TextKey::TeamDispatchDone) => "已完成",

        (Locale::En, TextKey::TeamDispatchFailed) => "Failed",
        (Locale::ZhCn, TextKey::TeamDispatchFailed) => "失败",

        (Locale::En, TextKey::TeamDispatchCancelled) => "Cancelled",
        (Locale::ZhCn, TextKey::TeamDispatchCancelled) => "已取消",

        (Locale::En, TextKey::TeamOpenPane) => "Open Pane",
        (Locale::ZhCn, TextKey::TeamOpenPane) => "打开终端",

        (Locale::En, TextKey::TeamCancelDispatch) => "Cancel",
        (Locale::ZhCn, TextKey::TeamCancelDispatch) => "取消",

        (Locale::En, TextKey::TeamInterruptAndSend) => "Interrupt & Send",
        (Locale::ZhCn, TextKey::TeamInterruptAndSend) => "中断并发送",

        (Locale::En, TextKey::TeamShowOutput) => "Show output",
        (Locale::ZhCn, TextKey::TeamShowOutput) => "展开输出",

        (Locale::En, TextKey::TeamHideOutput) => "Hide output",
        (Locale::ZhCn, TextKey::TeamHideOutput) => "收起输出",

        (Locale::En, TextKey::ThisDeviceBadge) => "This device",
        (Locale::ZhCn, TextKey::ThisDeviceBadge) => "本机",

        (Locale::En, TextKey::RenameServerAction) => "Rename Server",
        (Locale::ZhCn, TextKey::RenameServerAction) => "重命名服务器",

        (Locale::En, TextKey::CompatModalTitle) => "Incompatible Nodes Detected",
        (Locale::ZhCn, TextKey::CompatModalTitle) => "检测到不兼容节点",

        (Locale::En, TextKey::CompatModalDesc) => {
            "Some peers or local runners use an incompatible protocol version and have been isolated from main views."
        }
        (Locale::ZhCn, TextKey::CompatModalDesc) => {
            "部分远端节点或本机 Runner 使用了不兼容的协议版本，已从主界面中严格隔离。"
        }

        (Locale::En, TextKey::CompatActionExit) => "Exit",
        (Locale::ZhCn, TextKey::CompatActionExit) => "退出",

        (Locale::En, TextKey::CompatActionIgnoreContinue) => "Ignore Incompatible & Continue",
        (Locale::ZhCn, TextKey::CompatActionIgnoreContinue) => "忽略不兼容节点并继续",

        (Locale::En, TextKey::CompatSectionTitle) => "Compatibility & Cleanup",
        (Locale::ZhCn, TextKey::CompatSectionTitle) => "协议兼容性与清理",

        (Locale::En, TextKey::CompatAllClear) => {
            "All detected peers and local runners match the supported protocol window."
        }
        (Locale::ZhCn, TextKey::CompatAllClear) => {
            "所有已发现节点与本机 Runner 均在兼容协议窗口内。"
        }

        (Locale::En, TextKey::CompatPeersHeading) => "Isolated Incompatible Peers",
        (Locale::ZhCn, TextKey::CompatPeersHeading) => "已隔离的不兼容远端节点",

        (Locale::En, TextKey::CompatRunnersHeading) => "Isolated Incompatible Runners",
        (Locale::ZhCn, TextKey::CompatRunnersHeading) => "已隔离的不兼容本机 Runner",

        (Locale::En, TextKey::CompatForgetPeer) => "Forget Peer",
        (Locale::ZhCn, TextKey::CompatForgetPeer) => "遗忘节点",

        (Locale::En, TextKey::CompatTerminateRunner) => "Terminate Runner",
        (Locale::ZhCn, TextKey::CompatTerminateRunner) => "终止 Runner",

        (Locale::En, TextKey::CompatPolicyIgnored) => "Ignoring incompatible entities",
        (Locale::ZhCn, TextKey::CompatPolicyIgnored) => "已忽略不兼容实体",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_locale_is_english_and_toggle_switches() {
        let locale = Locale::default();
        assert_eq!(locale, Locale::En);
        assert_eq!(t(locale, TextKey::NavSessions), "Workspaces");
        assert_eq!(t(locale.toggle(), TextKey::NavSessions), "工作区");
    }
}
