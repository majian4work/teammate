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
    NavWorkspaces,
    NavNeedsYou,
    PaneNeedsYouLabel,
    PaneNeedsYouExpand,
    PaneNeedsYouCollapse,
    PaneNeedsYouOwnerOffline,
    PaneNeedsYouAlreadyDecided,
    PaneNeedsYouSubmitFailed,
    NavBots,
    NavServers,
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
    NewWorkspace,
    NewTerminal,
    ByWorkspace,
    ByServer,
    TabFiles,
    TabChanges,
    TabEnv,
    TerminalDrawer,
    SwitchServer,
    RenamePane,
    RenamePanePlaceholder,
    RenameServer,
    RenameServerPlaceholder,
    ServerNameRuleHint,
    ServerNameInvalidError,
    ServerNameTakenError,
    ResetWorkspaceAutoName,
    WorkspaceNameLockedTooltip,
    LeadTabTooltip,
    ActionUseCurrentFolder,
    CloseWorkspace,
    AddServer,
    ServerLabel,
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
    ActionReinstallServer,
    ServerStatusIncompatibleVersion,
    ServerStatusNewerVersion,
    ConnectingStatus,
    ConnectFailed,
    UpdateFailed,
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
    EnvKeyPlaceholder,
    EnvKeyShortPlaceholder,
    EnvValuePlaceholder,
    WorkspaceNoneSelectedHint,
    ReviewCommentPlaceholder,
    WorkspaceTitlePlaceholder,
    SshInputPlaceholder,
    SelfImproveGoalPlaceholder,
    BotNamePlaceholder,
    BotCronPlaceholder,
    BotPrecheckPlaceholder,
    MeshPeerAddrPlaceholder,
    WorkspaceNameOptionalLabel,
    IsolateDevContainerLabel,
    ServerLocalPathAliasesLabel,
    AdvancedLabel,
    ProbeOverSshLabel,
    BootstrapFallbackOptionA,
    BootstrapFallbackOptionB,
    SendReviewNote,
    RecentRunsTitle,
    EnvVariablesMenuAction,
    EnvVariablesMenuActionEnabled,
    SelfImprovePreparingWorktree,
    SelfImproveStartingAgentHint,
    SelfImproveStartingTerminal,
    SelfImproveSwitchSessionTooltip,
    SelfImproveSessionStopped,
    SelfImproveDeleteWorktreeAction,
    SelfImproveDeletingWorktreeStatus,
    SelfImproveWorktreeDeleted,
    SelfImproveWorktreeReady,
    SelfImprovePlanned,
    SelfImproveDeleteFailed,
    SelfImproveLaunchFailed,
    StartIsolatedShell,
    DaemonNotConnected,
    ActionRemember,
    ActionSave,
    ActionAdd,
    ActionRemove,
    LanguageSetting,
    LanguageSettingDesc,
    SettingsAboutTitle,
    SettingsAboutReleases,
    TerminalFontSizeSetting,
    TerminalFontSizeNote,
    TerminalScrollbackLinesSetting,
    TerminalScrollbackLinesNote,
    TerminalScrollbackLinesUnit,
    LabsSection,
    LabsBotsDesc,
    SidebarApprovalHintTooltip,
    SidebarUnreadHintTooltip,
    SelfImproveApprovalHintTooltip,
    SelfImproveUnreadHintTooltip,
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
    BootstrapStageDelegating,
    BootstrapStageFetching,
    BootstrapStageInstalling,
    BootstrapStageStarting,
    UpdateStatusDone,
    UpdatedViaPeer,
    UpdateStatusFailed,
    UpdatesReleaseSectionTitle,
    UpdatesLatestReleaseLabel,
    UpdatesCheckNowAction,
    UpgradeRollbackBannerTitle,
    UpgradeRollbackBannerDetail,
    UpgradeRollbackBannerDismissTooltip,
    UpdatesCheckingStatus,
    UpdatesCheckFailedStatus,
    UpdatesRateLimitedStatus,
    UpdatesCheckFailedNetworkNotice,
    UpdatesCheckFailedRateLimitNotice,
    UpdatesCheckFailedOtherNotice,
    UpdatesNoCompatibleRelease,
    UpdatesNoCompatibleReleaseWithTag,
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
    StatusStale,
    StatusSuperseded,
    StatusUpgrading,
    ProtocolMismatchTitle,
    ProtocolMismatchRestartDaemon,
    RestartStatusRestarting,
    ProtocolMismatchUpdateDesktop,
    ProtocolMismatchManualReinstall,
    ServerLocalAliasSuffix,
    ServerSshAliasPrefix,
    UserSettingsWaitingForClient,
    UserSettingsImportBackup,
    UserSettingsEditedBy,
    DynamicCredSourceLabel,
    DynamicCredSourceOffline,
    DynamicCredUseThisMachine,
    SplitPaneRight,
    SplitPaneDown,
    PaneZoomToggle,
    PaneZoomRestore,
    ActionRemoveServer,
    ServerGroupOnline,
    ServerGroupOther,
    ActionSend,
    ActionStop,
    ActionClose,
    ActionCancel,
    ActionCreate,
    ActionCopy,
    ActionPaste,
    ActionRefresh,
    ActionRunNow,
    ActionApprove,
    ActionReject,
    ActionDelete,
    ActionReprobe,
    ActionStartPane,
    ActionAddCustomCred,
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
    TabSync,
    TabSettingsGeneral,
    TabSettingsShortcuts,
    ClosePane,
    FocusNextPane,
    FocusPaneLeft,
    FocusPaneRight,
    FocusPaneUp,
    FocusPaneDown,
    QuickSwitcherOpen,
    CommandPaletteOpen,
    ShortcutsCategoryNavigation,
    ShortcutsCategoryTabs,
    ShortcutsCategoryPanes,
    ShortcutsCategoryTerminal,
    ShortcutsSearchPlaceholder,
    ShortcutsPressKeys,
    ShortcutsUnbound,
    ShortcutsModified,
    ShortcutsResetRowTooltip,
    ShortcutsResetAll,
    ShortcutsConfirmResetAll,
    ShortcutsConflictPrefix,
    ShortcutsConflictReplace,
    ShortcutsTerminalReservedWarn,
    ShortcutsNoMatches,
    ConfirmRemoveAction,
    ConfirmDeleteAction,
    MoreActionsTooltip,
    EmptyNoPanes,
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
    ReusedPaneDetail,
    PromotedAsActive,
    UnlinkedPane,
    NavTeams,
    TeamsSectionTitle,
    NewTeam,
    TeamListEmpty,
    TeamNamePlaceholder,
    TeamChatPlaceholder,
    TeamMembers,
    TeamAddMember,
    TeamKindAgent,
    TeamKindShell,
    TeamFilterMembersPlaceholder,
    TeamSelectMembersLabel,
    TeamKindHintAny,
    TeamDelete,
    TeamRenameMemberAlias,
    TeamRenameMemberAliasPlaceholder,
    TeamDeleteEmpty,
    TeamEmptyBadge,
    TeamEmptyBannerHint,
    TeamChatEmptyNoMembers,
    TeamChatEmptyNoMessages,
    TeamChatMessageTooLarge,
    TeamChainApproval,
    TeamConfirmDelete,
    TeamChainApprovalTooltip,
    TeamNoMoreWorkspaces,
    TeamAllLiveWorkspaces,
    TeamAuthorSystem,
    TeamNoteBadge,
    TeamReportBadge,
    DelegationParentTooltip,
    TeamReportChatOnlyTooltip,
    TeamReportPendingTooltip,
    TeamHopLimitReached,
    TeamSend,
    TeamDispatchQueued,
    TeamDispatchSent,
    TeamDispatchWaitingNextTurn,
    TeamDispatchRunning,
    TeamDispatchUndelivered,
    TeamDispatchNoSignal,
    TeamDispatchQuietPrefix,
    TeamDispatchMinutesUnit,
    TeamDispatchUndeliveredTooltip,
    AgentWorkingTooltip,
    UpdateSkippedReadOnlyLabel,
    DuplicateInstallNotice,
    TeamDispatchDone,
    TeamDispatchFailed,
    TeamDispatchCancelled,
    TeamOpenPane,
    TeamCancelDispatch,
    TeamShowOutput,
    TeamHideOutput,
    ThisDeviceBadge,
    RenameServerAction,
    CompatPeerForeignReason,
    CompatNeedsProtocolLabel,
    CompatModalTitle,
    CompatModalDesc,
    CompatActionGoToServersUpdate,
    CompatSectionTitle,
    CompatAllClear,
    CompatRunnersHeading,
    CompatTerminateRunner,
    CompatPolicyIgnored,
    CompatRunnerLabel,
    ProtocolLabel,
    DebugSupportedLabel,
    SelfImproveIsolatedLabel,
    DebugBinaryLabel,
    DebugBuildLabel,
    DebugDaemonLabel,
    DebugMeshLabel,
    BotPrecheckLabel,
    DebugViewportLabel,
    DebugBuffersLabel,
    DebugOpenTabsLabel,
    DebugStartedLabel,
    DebugServerLabel,
    DebugServersLabel,
    DebugOnlineSuffix,
    DebugActivePanesLabel,
    DebugHooksLabel,
    DebugInjectedLabel,
    DebugErrorsLabel,
    PairMeshServerAddrLabel,
    PairMeshThisServerLabel,
    PairMeshMtlsListenerLabel,
    TeamHopLabel,
    StatusReconnecting,
    BotStatusActive,
    BotStatusPaused,
    BotTriggerSchedulePrefix,
    BotTriggerEventPrefix,
    BotTriggerManual,
    LocalServerLabel,
    ManualSetupModalTitle,
    CopiedMeshJoinCommand,
    AllServersUpToDate,
    PreviewTruncatedNotice,
    DebugLocalDaemonTitle,
    DebugLocalDaemonSandboxTitle,
    DebugBuildUnknownOlder,
    DebugMeshDisabled,
    DebugViewportUnmeasured,
    DebugUnknownLabel,
    DebugOffsetLabel,
    DebugGridLabel,
    DebugNotAttached,
    DebugRunnerVersionUnknown,
    DebugRemoteUnknown,
    ConfirmStopAction,
    ShowDetails,
    HideDetails,
    CopyDetails,
    CopiedDetails,
    ActionDismiss,
    ActionRetryInstall,
    StatusNotInstalled,
    ServerConnectStatusVerifyingSsh,
    ServerConnectStatusConnecting,
    ServerConnectStatusFailed,
    ErrorServerAlreadyExists,
    ErrorServerNotPaired,
    ErrorSshAuthFailed,
    ErrorRemoteInstallPermission,
    ErrorHostNotFound,
    ErrorConnectionRefused,
    ErrorConnectionTimeout,
    ErrorRemoteDbIncompatible,
    ErrorRemoteStartFailed,
    ErrorRemoteOutdated,
    ErrorReleaseNotFound,
    ErrorDaemonUnavailable,
    ErrorConnectGeneric,
    ErrorUpdateGeneric,
    ErrorWorkspaceNotFound,
    ErrorWorkspaceNoRecordedWorktree,
    ErrorWorkspaceBusy,
    ErrorWorkspaceNotLocalOwner,
    ErrorWorkspaceSharedWorktree,
    ErrorWorkspaceRunnerAlive,
    ErrorWorkspaceInvalidTarget,
    ErrorWorkspaceGitFailed,
    ErrorWorkspaceInvalidRequest,
    ErrorWorkspaceStorage,
    ErrorWorkspaceInterrupted,
    ErrorWorkspaceRunnerMissing,
    ErrorWorkspaceRunnerSpawn,
    ErrorWorkspaceActionGeneric,
    TabTooltipOscTitle,
    TabTooltipAgent,
    TabTooltipTeam,
    TabTooltipAddress,
    TabTooltipDirectory,
    TabTooltipStatus,
    PaneStatusStarting,
    PaneStatusRunning,
    PaneStatusIdle,
    PaneStatusWaitingCredential,
    PaneStatusCompleted,
    PaneStatusFailed,
    PaneStatusOffline,
    TodoTitle,
    TodoGroupByAgent,
    TodoGroupByStatus,
    TodoGroupFlat,
    TodoGroupTooltip,
    TodoAdd,
    TodoAddPlaceholder,
    TodoEditPlaceholder,
    TodoScopeCurrent,
    TodoScopeAll,
    TodoUnassigned,
    TodoCompleted,
    TodoStatusPending,
    TodoStatusInProgress,
    TodoStatusBlocked,
    TodoStatusDone,
    TodoAssign,
    TodoJumpToPane,
    TodoEdit,
    TodoDelete,
    TodoConfirmDelete,
    TodoRailTooltip,
    TodoCycleStatusTooltip,
    TodoGroupCountTooltip,
    TodoMutateFailed,
    TodoErrInvalidTitle,
    TodoErrNotFound,
    TodoErrUnknownScope,
    TodoErrUnknownAssignee,
    TodoErrDaemonUnavailable,
    TodoLoading,
    TodoLoadFailed,
    PanelLoading,
}

pub fn t(locale: Locale, key: TextKey) -> &'static str {
    match (locale, key) {
        (Locale::En, TextKey::AppTitle) => "Teammate",
        (Locale::ZhCn, TextKey::AppTitle) => "Teammate",

        (Locale::En, TextKey::NavWorkspaces) => "Workspaces",
        (Locale::ZhCn, TextKey::NavWorkspaces) => "工作区",

        (Locale::En, TextKey::NavNeedsYou) => "Needs You",
        (Locale::ZhCn, TextKey::NavNeedsYou) => "待你处理",
        (Locale::En, TextKey::PaneNeedsYouLabel) => "Needs your decision",
        (Locale::ZhCn, TextKey::PaneNeedsYouLabel) => "等你决定",
        (Locale::En, TextKey::PaneNeedsYouExpand) => "Show full question",
        (Locale::ZhCn, TextKey::PaneNeedsYouExpand) => "展开完整问题",
        (Locale::En, TextKey::PaneNeedsYouCollapse) => "Collapse",
        (Locale::ZhCn, TextKey::PaneNeedsYouCollapse) => "收起",
        (Locale::En, TextKey::PaneNeedsYouOwnerOffline) => {
            "This pane's server is offline; decide after it reconnects."
        }
        (Locale::ZhCn, TextKey::PaneNeedsYouOwnerOffline) => {
            "此窗格所在服务器离线，重新连接后再决定。"
        }
        (Locale::En, TextKey::PaneNeedsYouAlreadyDecided) => {
            "This request was already decided elsewhere."
        }
        (Locale::ZhCn, TextKey::PaneNeedsYouAlreadyDecided) => "该请求已在别处决定。",
        (Locale::En, TextKey::PaneNeedsYouSubmitFailed) => "Could not submit: {error}",
        (Locale::ZhCn, TextKey::PaneNeedsYouSubmitFailed) => "提交失败：{error}",
        (Locale::En, TextKey::NavBots) => "Bots & Rules",
        (Locale::ZhCn, TextKey::NavBots) => "自动化 Bot",

        (Locale::En, TextKey::NavServers) => "Servers",
        (Locale::ZhCn, TextKey::NavServers) => "服务器",

        (Locale::En, TextKey::NavCredentials) => "Credentials",
        (Locale::ZhCn, TextKey::NavCredentials) => "凭据管理",

        (Locale::En, TextKey::NavSettings) => "Settings",
        (Locale::ZhCn, TextKey::NavSettings) => "设置",

        (Locale::En, TextKey::NavSelfImproveDebug) => "Self-Improve & Debug",
        (Locale::ZhCn, TextKey::NavSelfImproveDebug) => "自我改进与调试",

        (Locale::En, TextKey::TabSelfImprove) => "Self-Improve",
        (Locale::ZhCn, TextKey::TabSelfImprove) => "自我改进",

        (Locale::En, TextKey::TabDebug) => "Debug",
        (Locale::ZhCn, TextKey::TabDebug) => "调试",

        (Locale::En, TextKey::StartSelfImproveAgent) => "Start Self-Improve Agent",
        (Locale::ZhCn, TextKey::StartSelfImproveAgent) => "启动自我改进 Agent",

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
        (Locale::ZhCn, TextKey::SelfImproveDebugTitle) => "自我改进与调试",

        (Locale::En, TextKey::SelfImproveDebugSubtitle) => {
            "In-app Self-Improve workflow, live component versions, runner diagnostics, and recent events."
        }
        (Locale::ZhCn, TextKey::SelfImproveDebugSubtitle) => {
            "应用内自我改进工作流、各组件实时版本与构建时间、Runner 诊断及最近事件。"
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
        (Locale::ZhCn, TextKey::DebugRunnersTitle) => "运行中的 Runner 与标签页",

        (Locale::En, TextKey::DebugRunnersSubtitle) => {
            "Each tab owns an independent tmate-runner process; legacy runners lack VT snapshots until reopened in a new tab."
        }
        (Locale::ZhCn, TextKey::DebugRunnersSubtitle) => {
            "每个标签页对应独立 tmate-runner 进程；旧版 Runner 不支持 VT 屏幕快照，需新开标签页才会使用新版。"
        }

        (Locale::En, TextKey::DebugAuditTitle) => "Recent Events & Audit Log",
        (Locale::ZhCn, TextKey::DebugAuditTitle) => "最近事件与审计日志",

        (Locale::En, TextKey::DebugLegacyRunner) => "Legacy Runner (no VT snapshot)",
        (Locale::ZhCn, TextKey::DebugLegacyRunner) => "旧版 Runner（无 VT 快照）",

        (Locale::En, TextKey::DebugVtSnapshotReady) => "VT Snapshot Ready",
        (Locale::ZhCn, TextKey::DebugVtSnapshotReady) => "已启用 VT 快照",

        (Locale::En, TextKey::DebugActionOpenTab) => "Open",
        (Locale::ZhCn, TextKey::DebugActionOpenTab) => "跳转",

        (Locale::En, TextKey::NewWorkspace) => "New workspace",
        (Locale::ZhCn, TextKey::NewWorkspace) => "新建工作区",

        (Locale::En, TextKey::NewTerminal) => "New terminal",
        (Locale::ZhCn, TextKey::NewTerminal) => "新建终端",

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

        (Locale::En, TextKey::RenamePane) => "Rename",
        (Locale::ZhCn, TextKey::RenamePane) => "重命名",

        (Locale::En, TextKey::RenamePanePlaceholder) => "Workspace name",
        (Locale::ZhCn, TextKey::RenamePanePlaceholder) => "工作区名称",

        (Locale::En, TextKey::RenameServer) => "Rename Server",
        (Locale::ZhCn, TextKey::RenameServer) => "重命名服务器",

        (Locale::En, TextKey::RenameServerPlaceholder) => "e.g. gpu-lab, prod-01",
        (Locale::ZhCn, TextKey::RenameServerPlaceholder) => "例如 gpu-lab、prod-01",

        (Locale::En, TextKey::ServerNameRuleHint) => {
            "Lowercase letters, digits, ., _, - only (syncs across Mesh)."
        }
        (Locale::ZhCn, TextKey::ServerNameRuleHint) => {
            "仅支持小写字母、数字、.、_、-（全网同步）。"
        }

        (Locale::En, TextKey::ServerNameInvalidError) => {
            "Use [a-z0-9._-] only; cannot use reserved names like 'local' or w/t/p+digits."
        }
        (Locale::ZhCn, TextKey::ServerNameInvalidError) => {
            "仅允许 [a-z0-9._-]，不能使用保留名（如 local 或 w/t/p+数字）。"
        }

        (Locale::En, TextKey::ServerNameTakenError) => "This server name is already in use.",
        (Locale::ZhCn, TextKey::ServerNameTakenError) => "该服务器名称已被占用。",

        (Locale::En, TextKey::ResetWorkspaceAutoName) => "Reset to auto name",
        (Locale::ZhCn, TextKey::ResetWorkspaceAutoName) => "恢复自动命名",

        (Locale::En, TextKey::WorkspaceNameLockedTooltip) => "Custom name locked",
        (Locale::ZhCn, TextKey::WorkspaceNameLockedTooltip) => "自定义名称已锁定",

        (Locale::En, TextKey::LeadTabTooltip) => "Lead tab — its directory sets the Workspace root",
        (Locale::ZhCn, TextKey::LeadTabTooltip) => "主标签页 — 其目录决定工作区根目录",

        (Locale::En, TextKey::ActionUseCurrentFolder) => "Use current tab folder",
        (Locale::ZhCn, TextKey::ActionUseCurrentFolder) => "设为当前标签页目录",

        (Locale::En, TextKey::CloseWorkspace) => "Close workspace",
        (Locale::ZhCn, TextKey::CloseWorkspace) => "关闭工作区",

        (Locale::En, TextKey::AddServer) => "Add server",
        (Locale::ZhCn, TextKey::AddServer) => "添加服务器",

        (Locale::En, TextKey::ServerLabel) => "Server",
        (Locale::ZhCn, TextKey::ServerLabel) => "服务器",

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

        (Locale::En, TextKey::FilterSshConfigPlaceholder) => "Filter SSH config servers…",
        (Locale::ZhCn, TextKey::FilterSshConfigPlaceholder) => "搜索 SSH 配置服务器…",

        (Locale::En, TextKey::NoMatchingSshServers) => "No matching servers.",
        (Locale::ZhCn, TextKey::NoMatchingSshServers) => "没有匹配的服务器。",

        (Locale::En, TextKey::SetupServer) => "Connect",
        (Locale::ZhCn, TextKey::SetupServer) => "连接",

        (Locale::En, TextKey::ActionReconnectServer) => "Reconnect",
        (Locale::ZhCn, TextKey::ActionReconnectServer) => "重连",
        (Locale::En, TextKey::ActionReinstallServer) => "Update over SSH",
        (Locale::ZhCn, TextKey::ActionReinstallServer) => "通过 SSH 更新",
        (Locale::En, TextKey::ServerStatusIncompatibleVersion) => "Needs update",
        (Locale::ZhCn, TextKey::ServerStatusIncompatibleVersion) => "需要更新",
        (Locale::En, TextKey::ServerStatusNewerVersion) => "Newer version — update this machine",
        (Locale::ZhCn, TextKey::ServerStatusNewerVersion) => "版本较新 — 请更新本机",
        (Locale::En, TextKey::ConnectingStatus) => "Connecting…",
        (Locale::ZhCn, TextKey::ConnectingStatus) => "连接中…",
        (Locale::En, TextKey::ConnectFailed) => "Failed to connect",
        (Locale::ZhCn, TextKey::ConnectFailed) => "连接失败",
        (Locale::En, TextKey::UpdateFailed) => "Update failed",
        (Locale::ZhCn, TextKey::UpdateFailed) => "更新失败",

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

        (Locale::En, TextKey::DotenvPerServerLabel) => "Servers:",
        (Locale::ZhCn, TextKey::DotenvPerServerLabel) => "生效服务器：",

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
            "Add, edit, or delete custom secrets. Plaintext stays on trusted clients; metadata syncs across all servers."
        }
        (Locale::ZhCn, TextKey::CustomCredentialsNote) => {
            "支持新增、编辑和删除自定义凭据。明文仅保存在客户端，元数据自动同步至所有服务器。"
        }

        (Locale::En, TextKey::AutoCheckpointSetting) => "Background Auto-Checkpointing",
        (Locale::ZhCn, TextKey::AutoCheckpointSetting) => "后台自动同步快照",

        (Locale::En, TextKey::AutoCheckpointOffNote) => {
            "Off by default. Enable to periodically checkpoint workspace git state."
        }
        (Locale::ZhCn, TextKey::AutoCheckpointOffNote) => {
            "默认关闭。开启后将按间隔自动记录工作区 Git 快照。"
        }

        (Locale::En, TextKey::EnvKeyPlaceholder) => "Key (e.g. HTTP_PROXY)",
        (Locale::ZhCn, TextKey::EnvKeyPlaceholder) => "变量名（如 HTTP_PROXY）",
        (Locale::En, TextKey::EnvKeyShortPlaceholder) => "Key",
        (Locale::ZhCn, TextKey::EnvKeyShortPlaceholder) => "变量名",
        (Locale::En, TextKey::EnvValuePlaceholder) => "Value",
        (Locale::ZhCn, TextKey::EnvValuePlaceholder) => "变量值",
        (Locale::En, TextKey::WorkspaceNoneSelectedHint) => {
            "No workspace selected.\n\nClick + next to a server in the sidebar to open a terminal."
        }
        (Locale::ZhCn, TextKey::WorkspaceNoneSelectedHint) => {
            "未选择工作区。\n\n点击左侧栏服务器旁的 + 打开终端。"
        }
        (Locale::En, TextKey::ReviewCommentPlaceholder) => {
            "Add inline review comment for the agent"
        }
        (Locale::ZhCn, TextKey::ReviewCommentPlaceholder) => "为 Agent 添加行内代码审查意见",
        (Locale::En, TextKey::WorkspaceTitlePlaceholder) => {
            "Optional workspace title (auto-generated if empty)"
        }
        (Locale::ZhCn, TextKey::WorkspaceTitlePlaceholder) => "可选工作区名称（留空则自动生成）",
        (Locale::En, TextKey::SshInputPlaceholder) => {
            "ssh -p 2222 user@10.0.0.24  or  user@gpu-lab"
        }
        (Locale::ZhCn, TextKey::SshInputPlaceholder) => {
            "ssh -p 2222 user@10.0.0.24 或 user@gpu-lab"
        }
        (Locale::En, TextKey::SelfImproveGoalPlaceholder) => {
            "e.g. Add a keyboard shortcut to toggle the right inspector"
        }
        (Locale::ZhCn, TextKey::SelfImproveGoalPlaceholder) => {
            "例如：为右侧检查器面板新增快捷键切换"
        }
        (Locale::En, TextKey::BotNamePlaceholder) => "Bot rule name",
        (Locale::ZhCn, TextKey::BotNamePlaceholder) => "自动化规则名称",
        (Locale::En, TextKey::BotCronPlaceholder) => "Optional cron (e.g. */5 * * * *)",
        (Locale::ZhCn, TextKey::BotCronPlaceholder) => "可选 Cron 表达式（如 */5 * * * *）",
        (Locale::En, TextKey::BotPrecheckPlaceholder) => {
            "Optional precheck command (exit 0 to run)"
        }
        (Locale::ZhCn, TextKey::BotPrecheckPlaceholder) => "可选预检命令（退出码为 0 时执行）",
        (Locale::En, TextKey::MeshPeerAddrPlaceholder) => "e.g. 10.0.0.15:47890 or gpu.lan:47890",
        (Locale::ZhCn, TextKey::MeshPeerAddrPlaceholder) => {
            "例如：10.0.0.15:47890 或 gpu.lan:47890"
        }
        (Locale::En, TextKey::WorkspaceNameOptionalLabel) => "Workspace name (optional)",
        (Locale::ZhCn, TextKey::WorkspaceNameOptionalLabel) => "工作区名称（可选）",
        (Locale::En, TextKey::IsolateDevContainerLabel) => "Isolate in Dev Container",
        (Locale::ZhCn, TextKey::IsolateDevContainerLabel) => "在 Dev Container 中隔离运行",
        (Locale::En, TextKey::ServerLocalPathAliasesLabel) => "Server-local path aliases",
        (Locale::ZhCn, TextKey::ServerLocalPathAliasesLabel) => "服务器本地路径别名",
        (Locale::En, TextKey::AdvancedLabel) => "Advanced",
        (Locale::ZhCn, TextKey::AdvancedLabel) => "高级选项",
        (Locale::En, TextKey::ProbeOverSshLabel) => "Probe over SSH",
        (Locale::ZhCn, TextKey::ProbeOverSshLabel) => "通过 SSH 探测",
        (Locale::En, TextKey::BootstrapFallbackOptionA) => {
            "Fallback option A — Download on desktop & SCP"
        }
        (Locale::ZhCn, TextKey::BootstrapFallbackOptionA) => "备选方案 A — 本机下载并 SCP 上传",
        (Locale::En, TextKey::BootstrapFallbackOptionB) => {
            "Fallback option B — Run directly on server"
        }
        (Locale::ZhCn, TextKey::BootstrapFallbackOptionB) => "备选方案 B — 在服务器上直接运行",
        (Locale::En, TextKey::SendReviewNote) => "Send review note",
        (Locale::ZhCn, TextKey::SendReviewNote) => "发送审查意见",
        (Locale::En, TextKey::RecentRunsTitle) => "Recent runs",
        (Locale::ZhCn, TextKey::RecentRunsTitle) => "最近运行记录",
        (Locale::En, TextKey::EnvVariablesMenuAction) => "Environment variables",
        (Locale::ZhCn, TextKey::EnvVariablesMenuAction) => "环境变量",
        (Locale::En, TextKey::EnvVariablesMenuActionEnabled) => "Environment variables (on)",
        (Locale::ZhCn, TextKey::EnvVariablesMenuActionEnabled) => "环境变量（已启用）",
        (Locale::En, TextKey::SelfImprovePreparingWorktree) => {
            "Preparing isolated Self-Improve worktree…"
        }
        (Locale::ZhCn, TextKey::SelfImprovePreparingWorktree) => "正在准备隔离的自我改进工作树…",
        (Locale::En, TextKey::SelfImproveStartingAgentHint) => {
            "Creating git worktree and starting agent in the background."
        }
        (Locale::ZhCn, TextKey::SelfImproveStartingAgentHint) => {
            "正在后台创建 Git 工作树并启动 Agent。"
        }
        (Locale::En, TextKey::SelfImproveStartingTerminal) => {
            "Starting isolated Self-Improve agent terminal"
        }
        (Locale::ZhCn, TextKey::SelfImproveStartingTerminal) => "正在启动隔离的自我改进 Agent 终端",
        (Locale::En, TextKey::SelfImproveSwitchSessionTooltip) => "Switch Self-Improve session",
        (Locale::ZhCn, TextKey::SelfImproveSwitchSessionTooltip) => "切换自我改进会话",
        (Locale::En, TextKey::SelfImproveSessionStopped) => "Stopped",
        (Locale::ZhCn, TextKey::SelfImproveSessionStopped) => "已停止",
        (Locale::En, TextKey::SelfImproveDeleteWorktreeAction) => "Delete worktree & branch",
        (Locale::ZhCn, TextKey::SelfImproveDeleteWorktreeAction) => "删除 Worktree 与分支",
        (Locale::En, TextKey::SelfImproveDeletingWorktreeStatus) => "Deleting worktree…",
        (Locale::ZhCn, TextKey::SelfImproveDeletingWorktreeStatus) => "正在删除 Worktree…",
        (Locale::En, TextKey::SelfImproveWorktreeDeleted) => "Self-Improve worktree deleted",
        (Locale::ZhCn, TextKey::SelfImproveWorktreeDeleted) => "已删除自我改进 Worktree",
        (Locale::En, TextKey::SelfImproveWorktreeReady) => "Self-Improve worktree ready ({branch})",
        (Locale::ZhCn, TextKey::SelfImproveWorktreeReady) => "自我改进 Worktree 已就绪（{branch}）",
        (Locale::En, TextKey::SelfImprovePlanned) => "Self-Improve planned: {branch}",
        (Locale::ZhCn, TextKey::SelfImprovePlanned) => "已生成自我改进计划：{branch}",
        (Locale::En, TextKey::SelfImproveDeleteFailed) => {
            "Couldn't delete the Self-Improve worktree: {reason}"
        }
        (Locale::ZhCn, TextKey::SelfImproveDeleteFailed) => "无法删除自我改进 Worktree：{reason}",
        (Locale::En, TextKey::SelfImproveLaunchFailed) => "Couldn't start Self-Improve: {reason}",
        (Locale::ZhCn, TextKey::SelfImproveLaunchFailed) => "无法启动自我改进：{reason}",
        (Locale::En, TextKey::StartIsolatedShell) => "Start isolated shell",
        (Locale::ZhCn, TextKey::StartIsolatedShell) => "启动隔离终端",
        (Locale::En, TextKey::DaemonNotConnected) => "tmated: not connected",
        (Locale::ZhCn, TextKey::DaemonNotConnected) => "tmated：未连接",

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
        (Locale::En, TextKey::LanguageSettingDesc) => {
            "Switch between English and Simplified Chinese."
        }
        (Locale::ZhCn, TextKey::LanguageSettingDesc) => "在英文与简体中文之间即时切换。",
        (Locale::En, TextKey::SettingsAboutTitle) => "About Teammate",
        (Locale::ZhCn, TextKey::SettingsAboutTitle) => "关于 Teammate",
        (Locale::En, TextKey::SettingsAboutReleases) => "Releases",
        (Locale::ZhCn, TextKey::SettingsAboutReleases) => "发行版本",

        (Locale::En, TextKey::TerminalFontSizeSetting) => "Terminal Font Size",
        (Locale::ZhCn, TextKey::TerminalFontSizeSetting) => "终端字体大小",

        (Locale::En, TextKey::TerminalFontSizeNote) => {
            "Adjust the embedded terminal font size (takes effect immediately)"
        }
        (Locale::ZhCn, TextKey::TerminalFontSizeNote) => "调整内置终端的字体大小（立即生效）",

        (Locale::En, TextKey::TerminalScrollbackLinesSetting) => "Terminal Scrollback",
        (Locale::ZhCn, TextKey::TerminalScrollbackLinesSetting) => "终端回滚历史",

        (Locale::En, TextKey::TerminalScrollbackLinesNote) => {
            "Lines kept per terminal runner (1,000–50,000)"
        }
        (Locale::ZhCn, TextKey::TerminalScrollbackLinesNote) => {
            "每个终端 runner 保留的历史行数（1,000–50,000）"
        }

        (Locale::En, TextKey::TerminalScrollbackLinesUnit) => "lines",
        (Locale::ZhCn, TextKey::TerminalScrollbackLinesUnit) => "行",

        (Locale::En, TextKey::LabsSection) => "Labs",
        (Locale::ZhCn, TextKey::LabsSection) => "实验室",

        (Locale::En, TextKey::LabsBotsDesc) => {
            "Scheduled bots and automated rule triggers across workspaces."
        }
        (Locale::ZhCn, TextKey::LabsBotsDesc) => "跨工作区的定时机器人与自动化规则触发。",

        (Locale::En, TextKey::SidebarApprovalHintTooltip) => {
            "{n} waiting for you (approval or credential) in this workspace · click to jump"
        }
        (Locale::ZhCn, TextKey::SidebarApprovalHintTooltip) => {
            "本工作区有 {n} 个窗格等待你处理（审批或凭据）· 点击依次跳转"
        }
        (Locale::En, TextKey::SidebarUnreadHintTooltip) => {
            "{n} finished, not yet viewed in this workspace · click to jump"
        }
        (Locale::ZhCn, TextKey::SidebarUnreadHintTooltip) => {
            "本工作区有 {n} 个窗格已完成未查看 · 点击依次跳转"
        }
        (Locale::En, TextKey::SelfImproveApprovalHintTooltip) => {
            "Self-Improve & Debug · {n} waiting for your approval · click to jump"
        }
        (Locale::ZhCn, TextKey::SelfImproveApprovalHintTooltip) => {
            "自我改进与调试 · {n} 个会话等待你审批 · 点击依次跳转"
        }
        (Locale::En, TextKey::SelfImproveUnreadHintTooltip) => {
            "Self-Improve & Debug · {n} finished, not yet viewed · click to jump"
        }
        (Locale::ZhCn, TextKey::SelfImproveUnreadHintTooltip) => {
            "自我改进与调试 · {n} 个会话已完成未查看 · 点击依次跳转"
        }

        (Locale::En, TextKey::AgentWaitingApproval) => "Waiting for approval",
        (Locale::ZhCn, TextKey::AgentWaitingApproval) => "等待审批",

        (Locale::En, TextKey::AgentCompletedUnread) => "Completed (unread)",
        (Locale::ZhCn, TextKey::AgentCompletedUnread) => "已完成（未读）",

        (Locale::En, TextKey::AgentRunningTool) => "Running",
        (Locale::ZhCn, TextKey::AgentRunningTool) => "运行中",

        (Locale::En, TextKey::UpdatesTitle) => "Component Updates",
        (Locale::ZhCn, TextKey::UpdatesTitle) => "组件更新",

        (Locale::En, TextKey::UpdatesNote) => {
            "Same-platform servers transfer binaries directly over mTLS Mesh; cross-platform servers use GitHub Release."
        }
        (Locale::ZhCn, TextKey::UpdatesNote) => {
            "同系统架构服务器优先通过自身 mTLS Mesh 网络传输二进制，跨架构或按需走 GitHub Release。"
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
        (Locale::En, TextKey::BootstrapStageDelegating) => "Delegating to",
        (Locale::ZhCn, TextKey::BootstrapStageDelegating) => "委托给",
        (Locale::En, TextKey::BootstrapStageFetching) => "Fetching from {server}",
        (Locale::ZhCn, TextKey::BootstrapStageFetching) => "正在从 {server} 拉取",
        (Locale::En, TextKey::BootstrapStageInstalling) => "Installing via SSH…",
        (Locale::ZhCn, TextKey::BootstrapStageInstalling) => "通过 SSH 安装…",
        (Locale::En, TextKey::BootstrapStageStarting) => "Waiting for startup…",
        (Locale::ZhCn, TextKey::BootstrapStageStarting) => "等待启动…",
        (Locale::En, TextKey::UpdatesReleaseSectionTitle) => "Release Updates",
        (Locale::ZhCn, TextKey::UpdatesReleaseSectionTitle) => "正式版更新",
        (Locale::En, TextKey::UpdatesLatestReleaseLabel) => "Latest GitHub Release",
        (Locale::ZhCn, TextKey::UpdatesLatestReleaseLabel) => "GitHub 最新正式版",
        (Locale::En, TextKey::UpdatesCheckNowAction) => "Check for Updates",
        (Locale::ZhCn, TextKey::UpdatesCheckNowAction) => "检查更新",
        (Locale::En, TextKey::UpgradeRollbackBannerTitle) => {
            "Previous upgrade was automatically rolled back"
        }
        (Locale::ZhCn, TextKey::UpgradeRollbackBannerTitle) => "上次升级已自动回滚",
        (Locale::En, TextKey::UpgradeRollbackBannerDetail) => {
            "The local daemon restored the previous binary and database backup after startup health checks failed."
        }
        (Locale::ZhCn, TextKey::UpgradeRollbackBannerDetail) => {
            "由于新版本启动健康检查未通过，本机守护进程已自动恢复旧版本二进制与数据库备份。"
        }
        (Locale::En, TextKey::UpgradeRollbackBannerDismissTooltip) => "Dismiss rollback notice",
        (Locale::ZhCn, TextKey::UpgradeRollbackBannerDismissTooltip) => "关闭回滚提示",
        (Locale::En, TextKey::UpdatesCheckingStatus) => "Checking…",
        (Locale::ZhCn, TextKey::UpdatesCheckingStatus) => "检查中…",
        (Locale::En, TextKey::UpdatesCheckFailedStatus) => "Couldn't check for updates",
        (Locale::ZhCn, TextKey::UpdatesCheckFailedStatus) => "检查更新失败",
        (Locale::En, TextKey::UpdatesRateLimitedStatus) => {
            "Update check rate limited — try again later"
        }
        (Locale::ZhCn, TextKey::UpdatesRateLimitedStatus) => "检查更新触发限流，请稍后再试",
        (Locale::En, TextKey::UpdatesCheckFailedNetworkNotice) => {
            "Couldn't check for updates (network error)"
        }
        (Locale::ZhCn, TextKey::UpdatesCheckFailedNetworkNotice) => "检查更新失败（网络错误）",
        (Locale::En, TextKey::UpdatesCheckFailedRateLimitNotice) => {
            "Couldn't check for updates (GitHub rate limit)"
        }
        (Locale::ZhCn, TextKey::UpdatesCheckFailedRateLimitNotice) => "检查更新失败（GitHub 限流）",
        (Locale::En, TextKey::UpdatesCheckFailedOtherNotice) => {
            "Couldn't check for updates (unexpected error)"
        }
        (Locale::ZhCn, TextKey::UpdatesCheckFailedOtherNotice) => "检查更新失败（其他错误）",
        (Locale::En, TextKey::UpdatesNoCompatibleRelease) => "No compatible release available yet",
        (Locale::ZhCn, TextKey::UpdatesNoCompatibleRelease) => "暂无兼容的发布版本",
        (Locale::En, TextKey::UpdatesNoCompatibleReleaseWithTag) => {
            "No compatible release available yet (latest {tag})"
        }
        (Locale::ZhCn, TextKey::UpdatesNoCompatibleReleaseWithTag) => {
            "暂无兼容的发布版本（最新为 {tag}）"
        }
        (Locale::En, TextKey::UpdatesDevSyncSectionTitle) => "Dev Build Sync (Local)",
        (Locale::ZhCn, TextKey::UpdatesDevSyncSectionTitle) => "开发版同步（本地构建）",
        (Locale::En, TextKey::UpdatesDevSyncAction) => "Sync Build",
        (Locale::ZhCn, TextKey::UpdatesDevSyncAction) => "同步构建",
        (Locale::En, TextKey::UpdatesDevSyncAllAction) => "Sync All Compatible",
        (Locale::ZhCn, TextKey::UpdatesDevSyncAllAction) => "同步同平台服务器",
        (Locale::En, TextKey::UpdatesCrossPlatformBadge) => "Cross-platform",
        (Locale::ZhCn, TextKey::UpdatesCrossPlatformBadge) => "跨平台",
        (Locale::En, TextKey::UpdatesAheadOfReleaseBadge) => "Dev build",
        (Locale::ZhCn, TextKey::UpdatesAheadOfReleaseBadge) => "开发版",

        (Locale::En, TextKey::UpdateStatusDone) => "Updated",
        (Locale::ZhCn, TextKey::UpdateStatusDone) => "已更新",

        (Locale::En, TextKey::UpdatedViaPeer) => "Updated via {server}",
        (Locale::ZhCn, TextKey::UpdatedViaPeer) => "由 {server} 更新",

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
        (Locale::En, TextKey::StatusStale) => "Stale",
        (Locale::ZhCn, TextKey::StatusStale) => "长期离线",
        (Locale::En, TextKey::StatusSuperseded) => "Superseded",
        (Locale::ZhCn, TextKey::StatusSuperseded) => "已被新节点替代",

        (Locale::En, TextKey::StatusUpgrading) => "Upgrading",
        (Locale::ZhCn, TextKey::StatusUpgrading) => "升级中",

        (Locale::En, TextKey::ProtocolMismatchTitle) => "Version Mismatch",
        (Locale::ZhCn, TextKey::ProtocolMismatchTitle) => "版本不兼容",

        (Locale::En, TextKey::ProtocolMismatchRestartDaemon) => "Restart daemon",
        (Locale::ZhCn, TextKey::ProtocolMismatchRestartDaemon) => "重启守护进程",
        (Locale::En, TextKey::RestartStatusRestarting) => "Restarting…",
        (Locale::ZhCn, TextKey::RestartStatusRestarting) => "重启中…",

        (Locale::En, TextKey::ProtocolMismatchUpdateDesktop) => "Update Desktop",
        (Locale::ZhCn, TextKey::ProtocolMismatchUpdateDesktop) => "更新桌面端",

        (Locale::En, TextKey::ProtocolMismatchManualReinstall) => "Manual reinstall required",
        (Locale::ZhCn, TextKey::ProtocolMismatchManualReinstall) => "需要手动重装",

        (Locale::En, TextKey::ServerLocalAliasSuffix) => "(local)",
        (Locale::ZhCn, TextKey::ServerLocalAliasSuffix) => "（本机）",

        (Locale::En, TextKey::ServerSshAliasPrefix) => "SSH alias",
        (Locale::ZhCn, TextKey::ServerSshAliasPrefix) => "SSH 别名",

        (Locale::En, TextKey::UserSettingsWaitingForClient) => {
            "Shared settings unavailable — waiting for an online client"
        }
        (Locale::ZhCn, TextKey::UserSettingsWaitingForClient) => {
            "共享设置暂不可用 — 等待任一在线客户端同步"
        }

        (Locale::En, TextKey::UserSettingsImportBackup) => "Import local backup",
        (Locale::ZhCn, TextKey::UserSettingsImportBackup) => "导入本地备份",

        (Locale::En, TextKey::UserSettingsEditedBy) => "Edited by",
        (Locale::ZhCn, TextKey::UserSettingsEditedBy) => "最近编辑",

        (Locale::En, TextKey::DynamicCredSourceLabel) => "Source",
        (Locale::ZhCn, TextKey::DynamicCredSourceLabel) => "来源节点",

        (Locale::En, TextKey::DynamicCredSourceOffline) => "offline",
        (Locale::ZhCn, TextKey::DynamicCredSourceOffline) => "离线",

        (Locale::En, TextKey::DynamicCredUseThisMachine) => "Use this server",
        (Locale::ZhCn, TextKey::DynamicCredUseThisMachine) => "切到本机",

        (Locale::En, TextKey::SplitPaneRight) => "Split right",
        (Locale::ZhCn, TextKey::SplitPaneRight) => "左右分屏",

        (Locale::En, TextKey::SplitPaneDown) => "Split down",
        (Locale::ZhCn, TextKey::SplitPaneDown) => "上下分屏",

        (Locale::En, TextKey::PaneZoomToggle) => "Toggle pane zoom",
        (Locale::ZhCn, TextKey::PaneZoomToggle) => "缩放当前分屏",
        (Locale::En, TextKey::PaneZoomRestore) => "Unzoom pane",
        (Locale::ZhCn, TextKey::PaneZoomRestore) => "还原分屏缩放",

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
        (Locale::En, TextKey::ActionPaste) => "Paste",
        (Locale::ZhCn, TextKey::ActionPaste) => "粘贴",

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

        (Locale::En, TextKey::ActionStartPane) => "Open workspace",
        (Locale::ZhCn, TextKey::ActionStartPane) => "打开工作区",

        (Locale::En, TextKey::ActionAddCustomCred) => "Add credential",
        (Locale::ZhCn, TextKey::ActionAddCustomCred) => "新增凭据",

        (Locale::En, TextKey::ActionAddBot) => "Add rule",
        (Locale::ZhCn, TextKey::ActionAddBot) => "新增规则",

        (Locale::En, TextKey::ActionGeneratePlan) => "Plan Self-Improve",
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
        (Locale::ZhCn, TextKey::PairMeshTabInvite) => "邀请其他服务器",

        (Locale::En, TextKey::PairMeshTabJoin) => "Join others",
        (Locale::ZhCn, TextKey::PairMeshTabJoin) => "加入其他服务器",

        (Locale::En, TextKey::PairMeshInviteHint) => {
            "Generate a one-time token and run or paste it on the other server."
        }
        (Locale::ZhCn, TextKey::PairMeshInviteHint) => {
            "生成一次性令牌，在另一台服务器上运行或粘贴即可加入。"
        }

        (Locale::En, TextKey::PairMeshJoinHint) => {
            "Enter the address and one-time token from the other server."
        }
        (Locale::ZhCn, TextKey::PairMeshJoinHint) => "输入另一台服务器的地址和一次性令牌。",

        (Locale::En, TextKey::PairMeshPeerAddrLabel) => "Server address",
        (Locale::ZhCn, TextKey::PairMeshPeerAddrLabel) => "服务器地址",

        (Locale::En, TextKey::PairMeshTokenLabel) => "One-time Join Token",
        (Locale::ZhCn, TextKey::PairMeshTokenLabel) => "一次性配对令牌",

        (Locale::En, TextKey::AuditLogTitle) => "Security Audit Log",
        (Locale::ZhCn, TextKey::AuditLogTitle) => "安全审计日志",

        (Locale::En, TextKey::AuditLogNote) => {
            "Immutable record of credential toggles, Mesh zero-plaintext relays, and Needs You approval decisions (zero secret material logged)."
        }
        (Locale::ZhCn, TextKey::AuditLogNote) => {
            "记录凭据开关、跨服务器零明文代理转发及待你审批决策（绝不记录任何明文密钥）。"
        }

        (Locale::En, TextKey::EmptyNoAuditLog) => "No matching audit entries recorded yet.",
        (Locale::ZhCn, TextKey::EmptyNoAuditLog) => "暂无匹配的审计日志记录。",

        (Locale::En, TextKey::TabServerNodes) => "Servers",
        (Locale::ZhCn, TextKey::TabServerNodes) => "服务器",

        (Locale::En, TextKey::TabServerUpdates) => "Version",
        (Locale::ZhCn, TextKey::TabServerUpdates) => "版本",

        (Locale::En, TextKey::TabSync) => "Sync",
        (Locale::ZhCn, TextKey::TabSync) => "同步",

        (Locale::En, TextKey::TabSettingsGeneral) => "General",
        (Locale::ZhCn, TextKey::TabSettingsGeneral) => "常规",

        (Locale::En, TextKey::TabSettingsShortcuts) => "Keyboard Shortcuts",
        (Locale::ZhCn, TextKey::TabSettingsShortcuts) => "快捷键",

        (Locale::En, TextKey::ClosePane) => "Close pane",
        (Locale::ZhCn, TextKey::ClosePane) => "关闭窗格",

        (Locale::En, TextKey::FocusNextPane) => "Focus next pane",
        (Locale::ZhCn, TextKey::FocusNextPane) => "切换到下一个窗格",

        (Locale::En, TextKey::FocusPaneLeft) => "Focus pane left",
        (Locale::ZhCn, TextKey::FocusPaneLeft) => "切换到左侧窗格",

        (Locale::En, TextKey::FocusPaneRight) => "Focus pane right",
        (Locale::ZhCn, TextKey::FocusPaneRight) => "切换到右侧窗格",

        (Locale::En, TextKey::FocusPaneUp) => "Focus pane up",
        (Locale::ZhCn, TextKey::FocusPaneUp) => "切换到上方窗格",

        (Locale::En, TextKey::FocusPaneDown) => "Focus pane down",
        (Locale::ZhCn, TextKey::FocusPaneDown) => "切换到下方窗格",

        (Locale::En, TextKey::QuickSwitcherOpen) => "Quick switcher",
        (Locale::ZhCn, TextKey::QuickSwitcherOpen) => "快速切换",

        (Locale::En, TextKey::CommandPaletteOpen) => "Command palette",
        (Locale::ZhCn, TextKey::CommandPaletteOpen) => "命令面板",

        (Locale::En, TextKey::ShortcutsCategoryNavigation) => "Navigation",
        (Locale::ZhCn, TextKey::ShortcutsCategoryNavigation) => "导航",

        (Locale::En, TextKey::ShortcutsCategoryTabs) => "Tabs",
        (Locale::ZhCn, TextKey::ShortcutsCategoryTabs) => "标签页",

        (Locale::En, TextKey::ShortcutsCategoryPanes) => "Panes",
        (Locale::ZhCn, TextKey::ShortcutsCategoryPanes) => "窗格",

        (Locale::En, TextKey::ShortcutsCategoryTerminal) => "Terminal",
        (Locale::ZhCn, TextKey::ShortcutsCategoryTerminal) => "终端",

        (Locale::En, TextKey::ShortcutsSearchPlaceholder) => "Search shortcuts…",
        (Locale::ZhCn, TextKey::ShortcutsSearchPlaceholder) => "搜索快捷键…",

        (Locale::En, TextKey::ShortcutsPressKeys) => "Press keys…",
        (Locale::ZhCn, TextKey::ShortcutsPressKeys) => "请按下快捷键…",

        (Locale::En, TextKey::ShortcutsUnbound) => "Unbound",
        (Locale::ZhCn, TextKey::ShortcutsUnbound) => "未绑定",

        (Locale::En, TextKey::ShortcutsModified) => "Modified",
        (Locale::ZhCn, TextKey::ShortcutsModified) => "已修改",

        (Locale::En, TextKey::ShortcutsResetRowTooltip) => "Reset to default",
        (Locale::ZhCn, TextKey::ShortcutsResetRowTooltip) => "恢复默认",

        (Locale::En, TextKey::ShortcutsResetAll) => "Reset all",
        (Locale::ZhCn, TextKey::ShortcutsResetAll) => "全部重置",

        (Locale::En, TextKey::ShortcutsConfirmResetAll) => "Confirm reset",
        (Locale::ZhCn, TextKey::ShortcutsConfirmResetAll) => "确认重置",

        (Locale::En, TextKey::ShortcutsConflictPrefix) => "Conflicts with",
        (Locale::ZhCn, TextKey::ShortcutsConflictPrefix) => "与以下动作冲突：",

        (Locale::En, TextKey::ShortcutsConflictReplace) => "Replace",
        (Locale::ZhCn, TextKey::ShortcutsConflictReplace) => "替换",

        (Locale::En, TextKey::ShortcutsTerminalReservedWarn) => "Terminal reserved:",
        (Locale::ZhCn, TextKey::ShortcutsTerminalReservedWarn) => "终端常用键提示：",

        (Locale::En, TextKey::ShortcutsNoMatches) => "No matching shortcuts",
        (Locale::ZhCn, TextKey::ShortcutsNoMatches) => "没有匹配的快捷键",

        (Locale::En, TextKey::ConfirmRemoveAction) => "Confirm remove",
        (Locale::ZhCn, TextKey::ConfirmRemoveAction) => "确认移除",
        (Locale::En, TextKey::ConfirmDeleteAction) => "Confirm delete",
        (Locale::ZhCn, TextKey::ConfirmDeleteAction) => "确认删除",
        (Locale::En, TextKey::MoreActionsTooltip) => "More actions",
        (Locale::ZhCn, TextKey::MoreActionsTooltip) => "更多操作",

        (Locale::En, TextKey::EmptyNoPanes) => {
            "No workspaces yet. Click New workspace to open a persistent terminal or detected agent."
        }
        (Locale::ZhCn, TextKey::EmptyNoPanes) => {
            "暂无工作区。点击「新建工作区」启动持久化终端或已探测到的 Agent。"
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
        (Locale::ZhCn, TextKey::QuickSwitcherKindPane) => "窗格",
        (Locale::En, TextKey::QuickSwitcherKindWorkspace) => "Workspace",
        (Locale::ZhCn, TextKey::QuickSwitcherKindWorkspace) => "工作区",
        (Locale::En, TextKey::QuickSwitcherKindAction) => "Action",
        (Locale::ZhCn, TextKey::QuickSwitcherKindAction) => "命令",
        (Locale::En, TextKey::QuickSwitcherActionNewTab) => "New terminal tab",
        (Locale::ZhCn, TextKey::QuickSwitcherActionNewTab) => "新建终端标签页",
        (Locale::En, TextKey::QuickSwitcherActionCloseTab) => "Close active terminal tab",
        (Locale::ZhCn, TextKey::QuickSwitcherActionCloseTab) => "关闭当前终端标签页",
        (Locale::En, TextKey::QuickSwitcherActionRenameWorkspace) => "Rename workspace",
        (Locale::ZhCn, TextKey::QuickSwitcherActionRenameWorkspace) => "重命名工作区",
        (Locale::En, TextKey::QuickSwitcherActionSearchTerminal) => "Search terminal output",
        (Locale::ZhCn, TextKey::QuickSwitcherActionSearchTerminal) => "搜索终端输出",
        (Locale::En, TextKey::QuickSwitcherActionZoomIn) => "Terminal: Increase font size",
        (Locale::ZhCn, TextKey::QuickSwitcherActionZoomIn) => "终端：放大字号",
        (Locale::En, TextKey::QuickSwitcherActionZoomOut) => "Terminal: Decrease font size",
        (Locale::ZhCn, TextKey::QuickSwitcherActionZoomOut) => "终端：缩小字号",
        (Locale::En, TextKey::QuickSwitcherActionZoomReset) => "Terminal: Reset font size",
        (Locale::ZhCn, TextKey::QuickSwitcherActionZoomReset) => "终端：重置字号",
        (Locale::En, TextKey::QuickSwitcherActionNextTab) => "Next terminal tab",
        (Locale::ZhCn, TextKey::QuickSwitcherActionNextTab) => "切换到下一个标签页",
        (Locale::En, TextKey::QuickSwitcherActionPrevTab) => "Previous terminal tab",
        (Locale::ZhCn, TextKey::QuickSwitcherActionPrevTab) => "切换到上一个标签页",
        (Locale::En, TextKey::QuickSwitcherActionSplitPane) => "Split active pane",
        (Locale::ZhCn, TextKey::QuickSwitcherActionSplitPane) => "水平拆分当前窗格",
        (Locale::En, TextKey::QuickSwitcherActionToggleInspector) => "Toggle right inspector",
        (Locale::ZhCn, TextKey::QuickSwitcherActionToggleInspector) => "展开/收起右侧面板",
        (Locale::En, TextKey::QuickSwitcherActionSwitchLanguage) => "Switch language (EN / 中文)",
        (Locale::ZhCn, TextKey::QuickSwitcherActionSwitchLanguage) => "切换界面语言（中文 / EN）",

        (Locale::En, TextKey::EmptyNoMatchingFiles) => "No matching files.",
        (Locale::ZhCn, TextKey::EmptyNoMatchingFiles) => "没有匹配的文件。",

        (Locale::En, TextKey::EmptyNoChanges) => "Working tree clean across workspace repos.",
        (Locale::ZhCn, TextKey::EmptyNoChanges) => "工作区下各仓库均无未提交变更。",

        (Locale::En, TextKey::EmptyNoApprovals) => {
            "All clear. Agent decision requests wait in the pane that asked."
        }
        (Locale::ZhCn, TextKey::EmptyNoApprovals) => {
            "全部已处理。Agent 的决定请求在发起提问的窗格内等待。"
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

        (Locale::En, TextKey::ReusedPaneDetail) => "reused workspace",
        (Locale::ZhCn, TextKey::ReusedPaneDetail) => "复用已有工作区",

        (Locale::En, TextKey::PromotedAsActive) => "Promoted as Active",
        (Locale::ZhCn, TextKey::PromotedAsActive) => "已设为主写端",

        (Locale::En, TextKey::UnlinkedPane) => "Unlinked from Team",
        (Locale::ZhCn, TextKey::UnlinkedPane) => "已移出团队",

        (Locale::En, TextKey::NavTeams) => "Teams",
        (Locale::ZhCn, TextKey::NavTeams) => "团队",

        (Locale::En, TextKey::TeamsSectionTitle) => "Teams",
        (Locale::ZhCn, TextKey::TeamsSectionTitle) => "团队",

        (Locale::En, TextKey::NewTeam) => "New team",
        (Locale::ZhCn, TextKey::NewTeam) => "新建团队",

        (Locale::En, TextKey::TeamListEmpty) => {
            "No teams yet. Create a team to coordinate panes across all servers."
        }
        (Locale::ZhCn, TextKey::TeamListEmpty) => "暂无团队。创建一个团队来跨服务器协同多个窗格。",

        (Locale::En, TextKey::TeamNamePlaceholder) => "Team name (e.g. payments-v2)",
        (Locale::ZhCn, TextKey::TeamNamePlaceholder) => "团队名称（例如 payments-v2）",

        (Locale::En, TextKey::TeamChatPlaceholder) => {
            "Type @ to mention a member, @all for everyone"
        }
        (Locale::ZhCn, TextKey::TeamChatPlaceholder) => "输入 @ 提及成员，@all 发送给所有人",

        (Locale::En, TextKey::TeamMembers) => "Members",
        (Locale::ZhCn, TextKey::TeamMembers) => "成员",

        (Locale::En, TextKey::TeamAddMember) => "Add member",
        (Locale::ZhCn, TextKey::TeamAddMember) => "添加成员",
        (Locale::En, TextKey::TeamKindAgent) => "Agent team",
        (Locale::ZhCn, TextKey::TeamKindAgent) => "Agent 团队",
        (Locale::En, TextKey::TeamKindShell) => "Shell team",
        (Locale::ZhCn, TextKey::TeamKindShell) => "Shell 团队",
        (Locale::En, TextKey::TeamFilterMembersPlaceholder) => {
            "Filter panes by server, workspace, or agent…"
        }
        (Locale::ZhCn, TextKey::TeamFilterMembersPlaceholder) => {
            "按服务器、工作区或 Agent 搜索窗格…"
        }
        (Locale::En, TextKey::TeamSelectMembersLabel) => "Select members",
        (Locale::ZhCn, TextKey::TeamSelectMembersLabel) => "选择成员",
        (Locale::En, TextKey::TeamKindHintAny) => "Select at least 2 panes",
        (Locale::ZhCn, TextKey::TeamKindHintAny) => "至少选择 2 个成员",

        (Locale::En, TextKey::TeamDelete) => "Delete team",
        (Locale::ZhCn, TextKey::TeamDelete) => "删除团队",
        (Locale::En, TextKey::TeamRenameMemberAlias) => "Rename alias",
        (Locale::ZhCn, TextKey::TeamRenameMemberAlias) => "重命名别名",
        (Locale::En, TextKey::TeamRenameMemberAliasPlaceholder) => "Member alias (e.g. reviewer)",
        (Locale::ZhCn, TextKey::TeamRenameMemberAliasPlaceholder) => "成员别名（如 reviewer）",
        (Locale::En, TextKey::TeamDeleteEmpty) => "Delete empty team",
        (Locale::ZhCn, TextKey::TeamDeleteEmpty) => "删除空团队",
        (Locale::En, TextKey::TeamEmptyBadge) => "Empty",
        (Locale::ZhCn, TextKey::TeamEmptyBadge) => "空",
        (Locale::En, TextKey::TeamEmptyBannerHint) => {
            "No members left in this team. Chat history is preserved."
        }
        (Locale::ZhCn, TextKey::TeamEmptyBannerHint) => "该团队当前没有成员，历史聊天记录仍保留。",
        (Locale::En, TextKey::TeamChatEmptyNoMembers) => {
            "No members yet. Right-click the team or click + to add panes."
        }
        (Locale::ZhCn, TextKey::TeamChatEmptyNoMembers) => {
            "暂无成员。右键点击团队或点击 + 添加窗格。"
        }
        (Locale::En, TextKey::TeamChatEmptyNoMessages) => "@mention a member to start.",
        (Locale::ZhCn, TextKey::TeamChatEmptyNoMessages) => "输入 @ 提及成员开始协作。",
        (Locale::En, TextKey::TeamChatMessageTooLarge) => {
            "Message too large to sync to other servers. Shorten it or split it into several messages."
        }
        (Locale::ZhCn, TextKey::TeamChatMessageTooLarge) => {
            "消息过大，无法同步到其他服务器。请缩短内容或拆成多条发送。"
        }
        (Locale::En, TextKey::TeamChainApproval) => "Chain approval",
        (Locale::ZhCn, TextKey::TeamChainApproval) => "链式审批",

        (Locale::En, TextKey::TeamConfirmDelete) => "Confirm delete",
        (Locale::ZhCn, TextKey::TeamConfirmDelete) => "确认删除",

        (Locale::En, TextKey::TeamChainApprovalTooltip) => {
            "Require Needs You approval before multi-hop agent-to-agent @mention dispatches run"
        }
        (Locale::ZhCn, TextKey::TeamChainApprovalTooltip) => {
            "开启后，多跳 Agent 间 @mention 派发需先在「待你处理」中审批通过"
        }

        (Locale::En, TextKey::TeamNoMoreWorkspaces) => "No matching active panes available.",
        (Locale::ZhCn, TextKey::TeamNoMoreWorkspaces) => "没有更多可添加的同类型活跃窗格。",

        (Locale::En, TextKey::TeamAllLiveWorkspaces) => "All live members",
        (Locale::ZhCn, TextKey::TeamAllLiveWorkspaces) => "所有在线成员",

        (Locale::En, TextKey::TeamAuthorSystem) => "System",
        (Locale::ZhCn, TextKey::TeamAuthorSystem) => "系统",

        (Locale::En, TextKey::TeamNoteBadge) => "Note",
        (Locale::ZhCn, TextKey::TeamNoteBadge) => "备注",
        (Locale::En, TextKey::TeamReportBadge) => "Report",
        (Locale::ZhCn, TextKey::TeamReportBadge) => "回报",
        (Locale::En, TextKey::DelegationParentTooltip) => "Delegated from",
        (Locale::ZhCn, TextKey::DelegationParentTooltip) => "委派自",
        (Locale::En, TextKey::TeamReportChatOnlyTooltip) => {
            "No addressed recipient: kept in chat only, never typed into a terminal"
        }
        (Locale::ZhCn, TextKey::TeamReportChatOnlyTooltip) => {
            "没有明确收件人：只保留在聊天中，不会输入到任何终端"
        }
        (Locale::En, TextKey::TeamReportPendingTooltip) => {
            "Unread Team report: the agent receives it on its next turn without any terminal input"
        }
        (Locale::ZhCn, TextKey::TeamReportPendingTooltip) => {
            "未读团队回报：Agent 会在下一次回合中收到，不会向终端输入任何内容"
        }

        (Locale::En, TextKey::TeamHopLimitReached) => "Hop limit reached",
        (Locale::ZhCn, TextKey::TeamHopLimitReached) => "已达转发上限",

        (Locale::En, TextKey::TeamSend) => "Send",
        (Locale::ZhCn, TextKey::TeamSend) => "发送",

        (Locale::En, TextKey::TeamDispatchQueued) => "Queued",
        (Locale::ZhCn, TextKey::TeamDispatchQueued) => "排队中",

        (Locale::En, TextKey::TeamDispatchSent) => "Sent",
        (Locale::ZhCn, TextKey::TeamDispatchSent) => "已发送",

        (Locale::En, TextKey::TeamDispatchWaitingNextTurn) => "Waiting for next turn",
        (Locale::ZhCn, TextKey::TeamDispatchWaitingNextTurn) => "等待目标下一轮",

        (Locale::En, TextKey::TeamDispatchRunning) => "Running",
        (Locale::ZhCn, TextKey::TeamDispatchRunning) => "执行中",

        (Locale::En, TextKey::TeamDispatchUndelivered) => "Undelivered",
        (Locale::ZhCn, TextKey::TeamDispatchUndelivered) => "未送达",

        (Locale::En, TextKey::TeamDispatchNoSignal) => "No completion signal",
        (Locale::ZhCn, TextKey::TeamDispatchNoSignal) => "无完成信号",

        (Locale::En, TextKey::TeamDispatchQuietPrefix) => "Quiet",
        (Locale::ZhCn, TextKey::TeamDispatchQuietPrefix) => "静默",

        (Locale::En, TextKey::TeamDispatchMinutesUnit) => "m",
        (Locale::ZhCn, TextKey::TeamDispatchMinutesUnit) => " 分钟",

        (Locale::En, TextKey::TeamDispatchUndeliveredTooltip) => {
            "No delivery acknowledgement after 30s"
        }
        (Locale::ZhCn, TextKey::TeamDispatchUndeliveredTooltip) => "30 秒未收到送达回执",

        (Locale::En, TextKey::AgentWorkingTooltip) => "Agent is working on a request",
        (Locale::ZhCn, TextKey::AgentWorkingTooltip) => "Agent 正在处理请求",
        (Locale::En, TextKey::UpdateSkippedReadOnlyLabel) => "Skipped (read-only install dir)",
        (Locale::ZhCn, TextKey::UpdateSkippedReadOnlyLabel) => "已跳过（安装目录不可写）",
        (Locale::En, TextKey::DuplicateInstallNotice) => {
            "Two installations detected: {running} (running) and {current} (this window). Keep a single user-level install in ~/.local/bin and remove the extra copy."
        }
        (Locale::ZhCn, TextKey::DuplicateInstallNotice) => {
            "检测到两份安装：{running}（正在运行）、{current}（当前窗口）。建议仅保留一份 ~/.local/bin 用户级安装并移除多余副本。"
        }

        (Locale::En, TextKey::TeamDispatchDone) => "Done",
        (Locale::ZhCn, TextKey::TeamDispatchDone) => "已完成",

        (Locale::En, TextKey::TeamDispatchFailed) => "Failed",
        (Locale::ZhCn, TextKey::TeamDispatchFailed) => "失败",

        (Locale::En, TextKey::TeamDispatchCancelled) => "Cancelled",
        (Locale::ZhCn, TextKey::TeamDispatchCancelled) => "已取消",

        (Locale::En, TextKey::TeamOpenPane) => "Open pane",
        (Locale::ZhCn, TextKey::TeamOpenPane) => "打开窗格",

        (Locale::En, TextKey::TeamCancelDispatch) => "Cancel",
        (Locale::ZhCn, TextKey::TeamCancelDispatch) => "取消",

        (Locale::En, TextKey::TeamShowOutput) => "Show output",
        (Locale::ZhCn, TextKey::TeamShowOutput) => "展开输出",

        (Locale::En, TextKey::TeamHideOutput) => "Hide output",
        (Locale::ZhCn, TextKey::TeamHideOutput) => "收起输出",

        (Locale::En, TextKey::ThisDeviceBadge) => "This device",
        (Locale::ZhCn, TextKey::ThisDeviceBadge) => "本机",

        (Locale::En, TextKey::RenameServerAction) => "Rename server",
        (Locale::ZhCn, TextKey::RenameServerAction) => "重命名服务器",

        (Locale::En, TextKey::CompatModalTitle) => "Incompatible servers",
        (Locale::ZhCn, TextKey::CompatModalTitle) => "不兼容的服务器",

        (Locale::En, TextKey::CompatModalDesc) => {
            "Some servers or local runners use an incompatible protocol version and have been isolated from main views."
        }
        (Locale::ZhCn, TextKey::CompatModalDesc) => {
            "部分远端服务器或本机 Runner 使用了不兼容的协议版本，已从主界面中严格隔离。"
        }

        (Locale::En, TextKey::CompatActionGoToServersUpdate) => "Go to Servers to update",
        (Locale::ZhCn, TextKey::CompatActionGoToServersUpdate) => "前往服务器页更新",

        (Locale::En, TextKey::CompatSectionTitle) => "Compatibility & Cleanup",
        (Locale::ZhCn, TextKey::CompatSectionTitle) => "协议兼容性与清理",

        (Locale::En, TextKey::CompatAllClear) => {
            "All detected servers and local runners match the supported protocol window."
        }
        (Locale::ZhCn, TextKey::CompatAllClear) => {
            "所有已发现服务器与本机 Runner 均在兼容协议窗口内。"
        }

        (Locale::En, TextKey::CompatRunnersHeading) => "Isolated incompatible runners",
        (Locale::ZhCn, TextKey::CompatRunnersHeading) => "已隔离的不兼容本机 Runner",

        (Locale::En, TextKey::CompatTerminateRunner) => "Terminate runner",
        (Locale::ZhCn, TextKey::CompatTerminateRunner) => "终止 Runner",

        (Locale::En, TextKey::CompatPolicyIgnored) => "Ignoring incompatible entities",
        (Locale::ZhCn, TextKey::CompatPolicyIgnored) => "已忽略不兼容实体",

        (Locale::En, TextKey::CompatRunnerLabel) => "Runner",
        (Locale::ZhCn, TextKey::CompatRunnerLabel) => "运行器",
        (Locale::En, TextKey::CompatPeerForeignReason) => "Needs update",
        (Locale::ZhCn, TextKey::CompatPeerForeignReason) => "需要更新",
        (Locale::En, TextKey::CompatNeedsProtocolLabel) => "needs",
        (Locale::ZhCn, TextKey::CompatNeedsProtocolLabel) => "需要",

        (Locale::En, TextKey::ProtocolLabel) => "protocol",
        (Locale::ZhCn, TextKey::ProtocolLabel) => "协议",

        (Locale::En, TextKey::DebugSupportedLabel) => "supported",
        (Locale::ZhCn, TextKey::DebugSupportedLabel) => "支持范围",

        (Locale::En, TextKey::SelfImproveIsolatedLabel) => "Isolated",
        (Locale::ZhCn, TextKey::SelfImproveIsolatedLabel) => "隔离分支",

        (Locale::En, TextKey::DebugBinaryLabel) => "Binary",
        (Locale::ZhCn, TextKey::DebugBinaryLabel) => "二进制路径",

        (Locale::En, TextKey::DebugBuildLabel) => "Build",
        (Locale::ZhCn, TextKey::DebugBuildLabel) => "构建时间",
        (Locale::En, TextKey::DebugDaemonLabel) => "Daemon",
        (Locale::ZhCn, TextKey::DebugDaemonLabel) => "守护进程",
        (Locale::En, TextKey::DebugMeshLabel) => "Mesh",
        (Locale::ZhCn, TextKey::DebugMeshLabel) => "Mesh",
        (Locale::En, TextKey::BotPrecheckLabel) => "Precheck",
        (Locale::ZhCn, TextKey::BotPrecheckLabel) => "预检",

        (Locale::En, TextKey::DebugViewportLabel) => "Viewport",
        (Locale::ZhCn, TextKey::DebugViewportLabel) => "视口",

        (Locale::En, TextKey::DebugBuffersLabel) => "Buffers",
        (Locale::ZhCn, TextKey::DebugBuffersLabel) => "缓冲区",

        (Locale::En, TextKey::DebugOpenTabsLabel) => "Open Tabs",
        (Locale::ZhCn, TextKey::DebugOpenTabsLabel) => "打开标签页",

        (Locale::En, TextKey::DebugStartedLabel) => "Started",
        (Locale::ZhCn, TextKey::DebugStartedLabel) => "启动时间",

        (Locale::En, TextKey::DebugServerLabel) => "Server",
        (Locale::ZhCn, TextKey::DebugServerLabel) => "服务器",

        (Locale::En, TextKey::DebugServersLabel) => "Servers",
        (Locale::ZhCn, TextKey::DebugServersLabel) => "服务器数",

        (Locale::En, TextKey::DebugOnlineSuffix) => "online",
        (Locale::ZhCn, TextKey::DebugOnlineSuffix) => "在线",

        (Locale::En, TextKey::DebugActivePanesLabel) => "Active Panes",
        (Locale::ZhCn, TextKey::DebugActivePanesLabel) => "活跃窗格",

        (Locale::En, TextKey::DebugHooksLabel) => "Hooks",
        (Locale::ZhCn, TextKey::DebugHooksLabel) => "Hook",

        (Locale::En, TextKey::DebugInjectedLabel) => "Injected",
        (Locale::ZhCn, TextKey::DebugInjectedLabel) => "已注入",

        (Locale::En, TextKey::DebugErrorsLabel) => "Errors",
        (Locale::ZhCn, TextKey::DebugErrorsLabel) => "错误数",

        (Locale::En, TextKey::PairMeshServerAddrLabel) => "Server address",
        (Locale::ZhCn, TextKey::PairMeshServerAddrLabel) => "服务器地址",

        (Locale::En, TextKey::PairMeshThisServerLabel) => "This server",
        (Locale::ZhCn, TextKey::PairMeshThisServerLabel) => "本机服务器",

        (Locale::En, TextKey::PairMeshMtlsListenerLabel) => "mTLS listener",
        (Locale::ZhCn, TextKey::PairMeshMtlsListenerLabel) => "mTLS 监听地址",

        (Locale::En, TextKey::TeamHopLabel) => "hop",
        (Locale::ZhCn, TextKey::TeamHopLabel) => "跳转",

        (Locale::En, TextKey::StatusReconnecting) => "Reconnecting…",
        (Locale::ZhCn, TextKey::StatusReconnecting) => "正在重连…",

        (Locale::En, TextKey::BotStatusActive) => "Active",
        (Locale::ZhCn, TextKey::BotStatusActive) => "运行中",

        (Locale::En, TextKey::BotStatusPaused) => "Paused",
        (Locale::ZhCn, TextKey::BotStatusPaused) => "已暂停",

        (Locale::En, TextKey::BotTriggerSchedulePrefix) => "Schedule",
        (Locale::ZhCn, TextKey::BotTriggerSchedulePrefix) => "定时",

        (Locale::En, TextKey::BotTriggerEventPrefix) => "Event",
        (Locale::ZhCn, TextKey::BotTriggerEventPrefix) => "事件",

        (Locale::En, TextKey::BotTriggerManual) => "Manual",
        (Locale::ZhCn, TextKey::BotTriggerManual) => "手动",

        (Locale::En, TextKey::LocalServerLabel) => "Local",
        (Locale::ZhCn, TextKey::LocalServerLabel) => "本机",

        (Locale::En, TextKey::ManualSetupModalTitle) => "Manual Setup",
        (Locale::ZhCn, TextKey::ManualSetupModalTitle) => "手动配置",

        (Locale::En, TextKey::CopiedMeshJoinCommand) => "Copied Mesh join command.",
        (Locale::ZhCn, TextKey::CopiedMeshJoinCommand) => "已复制 Mesh 加入命令。",

        (Locale::En, TextKey::AllServersUpToDate) => "All servers are already up to date.",
        (Locale::ZhCn, TextKey::AllServersUpToDate) => "所有服务器均已是最新版本。",

        (Locale::En, TextKey::PreviewTruncatedNotice) => {
            "(Preview truncated at 256 KiB to preserve low memory)"
        }
        (Locale::ZhCn, TextKey::PreviewTruncatedNotice) => "（为节省内存，预览已截断至 256 KiB）",

        (Locale::En, TextKey::DebugLocalDaemonTitle) => "tmated (Local Daemon)",
        (Locale::ZhCn, TextKey::DebugLocalDaemonTitle) => "tmated（本机守护进程）",

        (Locale::En, TextKey::DebugLocalDaemonSandboxTitle) => "tmated (Local Daemon · SANDBOX)",
        (Locale::ZhCn, TextKey::DebugLocalDaemonSandboxTitle) => "tmated（本机守护进程 · 沙箱）",

        (Locale::En, TextKey::DebugBuildUnknownOlder) => "unknown (older tmated)",
        (Locale::ZhCn, TextKey::DebugBuildUnknownOlder) => "未知（旧版 tmated）",

        (Locale::En, TextKey::DebugMeshDisabled) => "disabled",
        (Locale::ZhCn, TextKey::DebugMeshDisabled) => "未启用",

        (Locale::En, TextKey::DebugViewportUnmeasured) => "unmeasured",
        (Locale::ZhCn, TextKey::DebugViewportUnmeasured) => "未测量",

        (Locale::En, TextKey::DebugUnknownLabel) => "unknown",
        (Locale::ZhCn, TextKey::DebugUnknownLabel) => "未知",

        (Locale::En, TextKey::DebugOffsetLabel) => "offset",
        (Locale::ZhCn, TextKey::DebugOffsetLabel) => "偏移",

        (Locale::En, TextKey::DebugGridLabel) => "grid",
        (Locale::ZhCn, TextKey::DebugGridLabel) => "网格",

        (Locale::En, TextKey::DebugNotAttached) => "not attached",
        (Locale::ZhCn, TextKey::DebugNotAttached) => "未附着",

        (Locale::En, TextKey::DebugRunnerVersionUnknown) => "legacy/unknown",
        (Locale::ZhCn, TextKey::DebugRunnerVersionUnknown) => "旧版/未知",

        (Locale::En, TextKey::DebugRemoteUnknown) => "Remote / Unknown",
        (Locale::ZhCn, TextKey::DebugRemoteUnknown) => "远程/未知",

        (Locale::En, TextKey::ConfirmStopAction) => "Confirm stop?",
        (Locale::ZhCn, TextKey::ConfirmStopAction) => "确认停止？",

        (Locale::En, TextKey::ShowDetails) => "Details",
        (Locale::ZhCn, TextKey::ShowDetails) => "查看详情",

        (Locale::En, TextKey::HideDetails) => "Hide details",
        (Locale::ZhCn, TextKey::HideDetails) => "收起详情",

        (Locale::En, TextKey::CopyDetails) => "Copy details",
        (Locale::ZhCn, TextKey::CopyDetails) => "复制详情",

        (Locale::En, TextKey::CopiedDetails) => "Copied",
        (Locale::ZhCn, TextKey::CopiedDetails) => "已复制",

        (Locale::En, TextKey::ActionDismiss) => "Dismiss",
        (Locale::ZhCn, TextKey::ActionDismiss) => "关闭",

        (Locale::En, TextKey::ActionRetryInstall) => "Retry Install",
        (Locale::ZhCn, TextKey::ActionRetryInstall) => "重试安装",

        (Locale::En, TextKey::StatusNotInstalled) => "Not installed",
        (Locale::ZhCn, TextKey::StatusNotInstalled) => "未安装",

        (Locale::En, TextKey::ServerConnectStatusVerifyingSsh) => "Verifying SSH…",
        (Locale::ZhCn, TextKey::ServerConnectStatusVerifyingSsh) => "正在验证 SSH…",

        (Locale::En, TextKey::ServerConnectStatusConnecting) => "Connecting…",
        (Locale::ZhCn, TextKey::ServerConnectStatusConnecting) => "连接中…",

        (Locale::En, TextKey::ServerConnectStatusFailed) => "Connection failed",
        (Locale::ZhCn, TextKey::ServerConnectStatusFailed) => "连接失败",

        (Locale::En, TextKey::ErrorServerAlreadyExists) => "This server is already in your list.",
        (Locale::ZhCn, TextKey::ErrorServerAlreadyExists) => "该服务器已在列表中，无需重复添加。",

        (Locale::En, TextKey::ErrorServerNotPaired) => {
            "This server is not paired with this device. Please reconnect."
        }
        (Locale::ZhCn, TextKey::ErrorServerNotPaired) => "该服务器未与本机配对，请重新连接。",

        (Locale::En, TextKey::ErrorSshAuthFailed) => {
            "SSH authentication failed. Add an SSH key or enable ssh-agent (password prompts are not supported)."
        }
        (Locale::ZhCn, TextKey::ErrorSshAuthFailed) => {
            "SSH 认证失败，请配置 SSH 密钥或启用 ssh-agent（不支持交互式密码输入）。"
        }

        (Locale::En, TextKey::ErrorRemoteInstallPermission) => {
            "Could not write installation files on the remote server (permission denied). Check directory permissions on the server."
        }
        (Locale::ZhCn, TextKey::ErrorRemoteInstallPermission) => {
            "无法在远端服务器写入安装文件（权限不足），请检查服务器目录权限。"
        }

        (Locale::En, TextKey::ErrorHostNotFound) => {
            "Could not resolve the server hostname. Check the host address."
        }
        (Locale::ZhCn, TextKey::ErrorHostNotFound) => "无法解析服务器主机名，请检查地址是否正确。",

        (Locale::En, TextKey::ErrorConnectionRefused) => {
            "Could not reach the server. Check that SSH is running and the port is open."
        }
        (Locale::ZhCn, TextKey::ErrorConnectionRefused) => {
            "无法连接到服务器，请检查网络、SSH 服务及端口是否开放。"
        }

        (Locale::En, TextKey::ErrorConnectionTimeout) => {
            "Connection timed out. Check network connectivity and try again."
        }
        (Locale::ZhCn, TextKey::ErrorConnectionTimeout) => "连接超时，请检查网络后重试。",

        (Locale::En, TextKey::ErrorRemoteDbIncompatible) => {
            "The remote server has an older incompatible state database. Reset or reinstall it to continue."
        }
        (Locale::ZhCn, TextKey::ErrorRemoteDbIncompatible) => {
            "远端服务器的本地数据版本不兼容，请清理旧数据或重新安装后再试。"
        }

        (Locale::En, TextKey::ErrorRemoteStartFailed) => {
            "Teammate was installed on the remote server, but failed to start."
        }
        (Locale::ZhCn, TextKey::ErrorRemoteStartFailed) => {
            "远端服务器已安装 Teammate，但启动失败。"
        }

        (Locale::En, TextKey::ErrorRemoteOutdated) => {
            "The remote server is running an incompatible older version. Update it over SSH."
        }
        (Locale::ZhCn, TextKey::ErrorRemoteOutdated) => {
            "远端服务器版本过旧或不兼容，请通过 SSH 更新。"
        }

        (Locale::En, TextKey::ErrorReleaseNotFound) => {
            "No matching installation package was found for this server's OS or architecture."
        }
        (Locale::ZhCn, TextKey::ErrorReleaseNotFound) => "未找到适用于该服务器系统或架构的安装包。",

        (Locale::En, TextKey::ErrorDaemonUnavailable) => {
            "The local Teammate service is unavailable. Please restart Teammate and try again."
        }
        (Locale::ZhCn, TextKey::ErrorDaemonUnavailable) => {
            "本机 Teammate 服务暂不可用，请重启后重试。"
        }

        (Locale::En, TextKey::ErrorConnectGeneric) => {
            "Could not connect to the server. Open details for diagnostic info."
        }
        (Locale::ZhCn, TextKey::ErrorConnectGeneric) => "连接服务器失败，可展开详情查看诊断信息。",

        (Locale::En, TextKey::ErrorUpdateGeneric) => {
            "Could not update the server. Open details for diagnostic info."
        }
        (Locale::ZhCn, TextKey::ErrorUpdateGeneric) => "更新服务器失败，可展开详情查看诊断信息。",

        (Locale::En, TextKey::ErrorWorkspaceNotFound) => "This workspace no longer exists.",
        (Locale::ZhCn, TextKey::ErrorWorkspaceNotFound) => "该工作区已不存在。",
        (Locale::En, TextKey::ErrorWorkspaceNoRecordedWorktree) => {
            "This workspace has no recorded worktree and its folder still exists. Remove it manually."
        }
        (Locale::ZhCn, TextKey::ErrorWorkspaceNoRecordedWorktree) => {
            "该工作区没有记录对应的 Worktree，且其目录仍然存在，请手动清理。"
        }
        (Locale::En, TextKey::ErrorWorkspaceBusy) => {
            "This workspace is busy with another operation. Try again in a moment."
        }
        (Locale::ZhCn, TextKey::ErrorWorkspaceBusy) => "该工作区正在执行其他操作，请稍后重试。",
        (Locale::En, TextKey::ErrorWorkspaceNotLocalOwner) => {
            "This workspace belongs to another server. Delete it on that server."
        }
        (Locale::ZhCn, TextKey::ErrorWorkspaceNotLocalOwner) => {
            "该工作区属于其他服务器，请在对应服务器上删除。"
        }
        (Locale::En, TextKey::ErrorWorkspaceSharedWorktree) => {
            "Another workspace is still using this worktree or branch. Close it first."
        }
        (Locale::ZhCn, TextKey::ErrorWorkspaceSharedWorktree) => {
            "其他工作区仍在使用该 Worktree 或分支，请先关闭它。"
        }
        (Locale::En, TextKey::ErrorWorkspaceRunnerAlive) => {
            "A terminal in this workspace is still running. Close it and try again."
        }
        (Locale::ZhCn, TextKey::ErrorWorkspaceRunnerAlive) => {
            "该工作区中仍有终端在运行，请关闭后重试。"
        }
        (Locale::En, TextKey::ErrorWorkspaceInvalidTarget) => {
            "The recorded worktree path or branch is not valid. Remove it manually."
        }
        (Locale::ZhCn, TextKey::ErrorWorkspaceInvalidTarget) => {
            "记录的 Worktree 路径或分支无效，请手动清理。"
        }
        (Locale::En, TextKey::ErrorWorkspaceGitFailed) => {
            "A Git operation on the worktree or branch failed. Check the repository and try again."
        }
        (Locale::ZhCn, TextKey::ErrorWorkspaceGitFailed) => {
            "Worktree 或分支的 Git 操作失败，请检查仓库后重试。"
        }
        (Locale::En, TextKey::ErrorWorkspaceInvalidRequest) => {
            "The request is missing the workspace. Refresh and try again."
        }
        (Locale::ZhCn, TextKey::ErrorWorkspaceInvalidRequest) => "请求缺少工作区，请刷新后重试。",
        (Locale::En, TextKey::ErrorWorkspaceStorage) => {
            "Could not read or write Teammate's local data. Check the disk and try again."
        }
        (Locale::ZhCn, TextKey::ErrorWorkspaceStorage) => "读写本地数据失败，请检查磁盘后重试。",
        (Locale::En, TextKey::ErrorWorkspaceInterrupted) => {
            "The background task stopped unexpectedly. Please try again."
        }
        (Locale::ZhCn, TextKey::ErrorWorkspaceInterrupted) => "后台任务意外中断，请重试。",
        (Locale::En, TextKey::ErrorWorkspaceRunnerMissing) => {
            "Teammate's terminal runner is missing. Reinstall Teammate and try again."
        }
        (Locale::ZhCn, TextKey::ErrorWorkspaceRunnerMissing) => {
            "未找到 Teammate 终端运行组件，请重新安装 Teammate 后重试。"
        }
        (Locale::En, TextKey::ErrorWorkspaceRunnerSpawn) => {
            "Could not start the terminal runner. Check disk space and permissions, then try again."
        }
        (Locale::ZhCn, TextKey::ErrorWorkspaceRunnerSpawn) => {
            "无法启动终端运行组件，请检查磁盘空间和权限后重试。"
        }
        (Locale::En, TextKey::ErrorWorkspaceActionGeneric) => {
            "The operation failed. Please try again."
        }
        (Locale::ZhCn, TextKey::ErrorWorkspaceActionGeneric) => "操作失败，请重试。",

        (Locale::En, TextKey::TabTooltipOscTitle) => "Terminal",
        (Locale::ZhCn, TextKey::TabTooltipOscTitle) => "终端标题",

        (Locale::En, TextKey::TabTooltipAgent) => "Agent",
        (Locale::ZhCn, TextKey::TabTooltipAgent) => "Agent",

        (Locale::En, TextKey::TabTooltipTeam) => "Team",
        (Locale::ZhCn, TextKey::TabTooltipTeam) => "团队",

        (Locale::En, TextKey::TabTooltipAddress) => "Address",
        (Locale::ZhCn, TextKey::TabTooltipAddress) => "地址",

        (Locale::En, TextKey::TabTooltipDirectory) => "Directory",
        (Locale::ZhCn, TextKey::TabTooltipDirectory) => "目录",

        (Locale::En, TextKey::TabTooltipStatus) => "Status",
        (Locale::ZhCn, TextKey::TabTooltipStatus) => "状态",

        (Locale::En, TextKey::PaneStatusStarting) => "Starting",
        (Locale::ZhCn, TextKey::PaneStatusStarting) => "启动中",

        (Locale::En, TextKey::PaneStatusRunning) => "Running",
        (Locale::ZhCn, TextKey::PaneStatusRunning) => "运行中",

        (Locale::En, TextKey::PaneStatusIdle) => "Idle",
        (Locale::ZhCn, TextKey::PaneStatusIdle) => "空闲",

        (Locale::En, TextKey::PaneStatusWaitingCredential) => "Waiting for credential",
        (Locale::ZhCn, TextKey::PaneStatusWaitingCredential) => "等待凭证",

        (Locale::En, TextKey::PaneStatusCompleted) => "Completed",
        (Locale::ZhCn, TextKey::PaneStatusCompleted) => "已完成",

        (Locale::En, TextKey::PaneStatusFailed) => "Failed",
        (Locale::ZhCn, TextKey::PaneStatusFailed) => "已失败",

        (Locale::En, TextKey::PaneStatusOffline) => "Offline",
        (Locale::ZhCn, TextKey::PaneStatusOffline) => "离线",

        (Locale::En, TextKey::TodoTitle) => "Todo",
        (Locale::ZhCn, TextKey::TodoTitle) => "待办",

        (Locale::En, TextKey::TodoGroupByAgent) => "By Agent",
        (Locale::ZhCn, TextKey::TodoGroupByAgent) => "按 Agent",

        (Locale::En, TextKey::TodoGroupByStatus) => "By Status",
        (Locale::ZhCn, TextKey::TodoGroupByStatus) => "按状态",

        (Locale::En, TextKey::TodoGroupFlat) => "Flat",
        (Locale::ZhCn, TextKey::TodoGroupFlat) => "平铺",

        (Locale::En, TextKey::TodoGroupTooltip) => "Change grouping",
        (Locale::ZhCn, TextKey::TodoGroupTooltip) => "切换分组方式",

        (Locale::En, TextKey::TodoAdd) => "Add todo",
        (Locale::ZhCn, TextKey::TodoAdd) => "添加待办",

        (Locale::En, TextKey::TodoAddPlaceholder) => "New todo… (Enter to add, Esc to cancel)",
        (Locale::ZhCn, TextKey::TodoAddPlaceholder) => "新待办…（Enter 添加，Esc 取消）",

        (Locale::En, TextKey::TodoEditPlaceholder) => "Edit title… (Enter to save, Esc to cancel)",
        (Locale::ZhCn, TextKey::TodoEditPlaceholder) => "编辑标题…（Enter 保存，Esc 取消）",

        (Locale::En, TextKey::TodoScopeCurrent) => "Current",
        (Locale::ZhCn, TextKey::TodoScopeCurrent) => "当前",

        (Locale::En, TextKey::TodoScopeAll) => "All",
        (Locale::ZhCn, TextKey::TodoScopeAll) => "全部",

        (Locale::En, TextKey::TodoUnassigned) => "Unassigned",
        (Locale::ZhCn, TextKey::TodoUnassigned) => "未指派",

        (Locale::En, TextKey::TodoCompleted) => "Completed ({n})",
        (Locale::ZhCn, TextKey::TodoCompleted) => "已完成（{n}）",

        (Locale::En, TextKey::TodoStatusPending) => "Pending",
        (Locale::ZhCn, TextKey::TodoStatusPending) => "待处理",

        (Locale::En, TextKey::TodoStatusInProgress) => "In Progress",
        (Locale::ZhCn, TextKey::TodoStatusInProgress) => "进行中",

        (Locale::En, TextKey::TodoStatusBlocked) => "Blocked",
        (Locale::ZhCn, TextKey::TodoStatusBlocked) => "受阻",

        (Locale::En, TextKey::TodoStatusDone) => "Done",
        (Locale::ZhCn, TextKey::TodoStatusDone) => "已完成",

        (Locale::En, TextKey::TodoAssign) => "Assign to Agent…",
        (Locale::ZhCn, TextKey::TodoAssign) => "指派给 Agent…",

        (Locale::En, TextKey::TodoJumpToPane) => "Jump to Pane",
        (Locale::ZhCn, TextKey::TodoJumpToPane) => "跳转到窗格",

        (Locale::En, TextKey::TodoEdit) => "Edit",
        (Locale::ZhCn, TextKey::TodoEdit) => "编辑",

        (Locale::En, TextKey::TodoDelete) => "Delete",
        (Locale::ZhCn, TextKey::TodoDelete) => "删除",

        (Locale::En, TextKey::TodoConfirmDelete) => "Confirm delete",
        (Locale::ZhCn, TextKey::TodoConfirmDelete) => "确认删除",

        (Locale::En, TextKey::TodoRailTooltip) => "Todo ({n} open)",
        (Locale::ZhCn, TextKey::TodoRailTooltip) => "待办（{n} 项未完成）",

        (Locale::En, TextKey::TodoCycleStatusTooltip) => "Change status",
        (Locale::ZhCn, TextKey::TodoCycleStatusTooltip) => "切换状态",

        (Locale::En, TextKey::TodoGroupCountTooltip) => "{active} in progress · {open} open",
        (Locale::ZhCn, TextKey::TodoGroupCountTooltip) => "{active} 项进行中 · {open} 项未完成",

        (Locale::En, TextKey::TodoMutateFailed) => "Couldn't update the todo",
        (Locale::ZhCn, TextKey::TodoMutateFailed) => "待办更新失败",
        (Locale::En, TextKey::TodoErrInvalidTitle) => "Todo title can't be empty",
        (Locale::ZhCn, TextKey::TodoErrInvalidTitle) => "待办标题不能为空",
        (Locale::En, TextKey::TodoErrNotFound) => "This todo no longer exists",
        (Locale::ZhCn, TextKey::TodoErrNotFound) => "该待办已不存在",
        (Locale::En, TextKey::TodoErrUnknownScope) => {
            "The todo's team or workspace no longer exists"
        }
        (Locale::ZhCn, TextKey::TodoErrUnknownScope) => "待办所属的团队或工作区已不存在",
        (Locale::En, TextKey::TodoErrUnknownAssignee) => {
            "The assigned agent is no longer available"
        }
        (Locale::ZhCn, TextKey::TodoErrUnknownAssignee) => "指派的 Agent 已不可用",
        (Locale::En, TextKey::TodoErrDaemonUnavailable) => "Couldn't reach the Teammate service",
        (Locale::ZhCn, TextKey::TodoErrDaemonUnavailable) => "无法连接 Teammate 服务",
        (Locale::En, TextKey::TodoLoading) => "Loading todos…",
        (Locale::ZhCn, TextKey::TodoLoading) => "正在加载待办…",
        (Locale::En, TextKey::PanelLoading) => "Loading…",
        (Locale::ZhCn, TextKey::PanelLoading) => "正在加载…",
        (Locale::En, TextKey::TodoLoadFailed) => "Couldn't load todos",
        (Locale::ZhCn, TextKey::TodoLoadFailed) => "待办加载失败",
    }
}

/// Classify a raw RPC / SSH / daemon error into a localized, user-facing message that never
/// exposes internal protocol or implementation terminology (`node-*`, `mTLS`, `tmated`,
/// `mesh_join`, raw Rust/serde errors). Raw details belong in logs or an expandable detail drawer.
pub fn format_user_facing_error(locale: Locale, raw: &str) -> String {
    t(
        locale,
        classify_user_facing_error(raw, TextKey::ErrorConnectGeneric),
    )
    .to_string()
}

/// Extracts the read-only install directory path from a structured
/// `install_dir_not_writable:<path>` error string.
pub fn extract_readonly_install_dir(raw: &str) -> Option<&str> {
    let marker = "install_dir_not_writable:";
    let start = raw.find(marker)? + marker.len();
    let rest = raw[start..].trim();
    let path = rest.lines().next().unwrap_or(rest).trim();
    if path.is_empty() { None } else { Some(path) }
}

/// Same error classification as [`format_user_facing_error`], but falls back to an
/// update-specific generic message when the raw error does not match a known category.
pub fn format_user_facing_update_error(locale: Locale, raw: &str) -> String {
    if let Some(path) = extract_readonly_install_dir(raw) {
        return match locale {
            Locale::En => format!(
                "Install directory is not writable ({path}); automatic updates are unavailable. Re-run the install script or switch to the default user directory (~/.local/bin)."
            ),
            Locale::ZhCn => format!(
                "安装目录不可写（{path}），无法自动更新。请重新运行安装脚本，或改用默认的用户目录安装（~/.local/bin）。"
            ),
        };
    }
    t(
        locale,
        classify_user_facing_error(raw, TextKey::ErrorUpdateGeneric),
    )
    .to_string()
}

/// Localizes a failed workspace / Self-Improve worktree action from the daemon's structured
/// error `code` (`daemon_unavailable` when the local daemon is unreachable, `None` for other
/// transport failures), so no raw code or English daemon text reaches
/// the UI.
pub fn format_workspace_action_error(locale: Locale, code: Option<&str>, raw: &str) -> String {
    let key = match code {
        Some("not_found") => TextKey::ErrorWorkspaceNotFound,
        Some("invalid_workspace") => TextKey::ErrorWorkspaceNoRecordedWorktree,
        Some("busy") => TextKey::ErrorWorkspaceBusy,
        Some("not_local_owner") => TextKey::ErrorWorkspaceNotLocalOwner,
        Some("shared_worktree") => TextKey::ErrorWorkspaceSharedWorktree,
        Some("runner_alive") => TextKey::ErrorWorkspaceRunnerAlive,
        Some("invalid_worktree_path" | "invalid_branch") => TextKey::ErrorWorkspaceInvalidTarget,
        Some("self_evolve_delete" | "self_evolve_worktree") => TextKey::ErrorWorkspaceGitFailed,
        Some("daemon_unavailable") => TextKey::ErrorDaemonUnavailable,
        Some("invalid_request") => TextKey::ErrorWorkspaceInvalidRequest,
        Some("store_error" | "storage") => TextKey::ErrorWorkspaceStorage,
        Some("self_evolve_join") => TextKey::ErrorWorkspaceInterrupted,
        Some("runner_missing") => TextKey::ErrorWorkspaceRunnerMissing,
        Some("runner_spawn") => TextKey::ErrorWorkspaceRunnerSpawn,
        Some(_) => TextKey::ErrorWorkspaceActionGeneric,
        None => classify_user_facing_error(raw, TextKey::ErrorWorkspaceActionGeneric),
    };
    t(locale, key).to_string()
}

fn classify_user_facing_error(raw: &str, fallback: TextKey) -> TextKey {
    let lc = raw.to_ascii_lowercase();
    if lc.contains("already_exists") || lc.contains("server already exists") {
        TextKey::ErrorServerAlreadyExists
    } else if lc.contains("peer rejected join")
        || lc.contains("rejected join")
        || lc.contains("mesh_join")
        || lc.contains("unknown peer")
        || lc.contains("unknown_peer")
        || lc.contains("not paired")
        || lc.contains("mtls")
        || lc.contains("tls handshake")
        || lc.contains("certificate")
        || lc.contains("invalid_token")
        || lc.contains("join token")
        || lc.contains("unauthorized")
    {
        TextKey::ErrorServerNotPaired
    } else if lc.contains("incompatible database schema")
        || lc.contains("database schema")
        || lc.contains("schema version")
    {
        TextKey::ErrorRemoteDbIncompatible
    } else if lc.contains("failed to start")
        || lc.contains("did not become ready")
        || lc.contains("tmated.log")
        || lc.contains("tm_daemon_start_failed")
        || lc.contains("ipc socket")
        || lc.contains("installed but")
    {
        TextKey::ErrorRemoteStartFailed
    } else if lc.contains("permission denied (publickey")
        || lc.contains("permission denied (password")
        || lc.contains("permission denied (keyboard-interactive")
        || lc.contains("permission denied (gssapi")
        || lc.contains("permission denied, please try again")
        || lc.contains("publickey")
        || lc.contains("authentication failed")
        || lc.contains("host key verification failed")
        || lc.contains("too many authentication failures")
    {
        TextKey::ErrorSshAuthFailed
    } else if ((lc.contains("ssh mkdir failed:")
        || lc.contains("scp failed:")
        || lc.contains("mkdir:")
        || lc.contains("cannot create directory"))
        && (lc.contains("permission denied") || lc.contains("read-only file system")))
        || lc.contains("read-only file system")
    {
        TextKey::ErrorRemoteInstallPermission
    } else if lc.contains("could not resolve hostname")
        || lc.contains("name or service not known")
        || lc.contains("nodename nor servname")
        || lc.contains("temporary failure in name resolution")
        || lc.contains("no such host")
        || raw.contains("不知道这样的主机")
    {
        TextKey::ErrorHostNotFound
    } else if lc.contains("timed out") || lc.contains("timeout") {
        TextKey::ErrorConnectionTimeout
    } else if lc.contains("connection refused")
        || lc.contains("no route to host")
        || lc.contains("network is unreachable")
        || lc.contains("connection reset")
        || lc.contains("connection closed by")
        || lc.contains("banner exchange")
    {
        TextKey::ErrorConnectionRefused
    } else if lc.contains("unknown variant")
        || lc.contains("protocol mismatch")
        || lc.contains("incompatible version")
        || lc.contains("hello_ack")
        || lc.contains("unsupported protocol")
        || lc.contains("foreign")
    {
        TextKey::ErrorRemoteOutdated
    } else if lc.contains("404")
        || lc.contains("no release")
        || lc.contains("no matching artifact")
        || lc.contains("no local binaries")
        || lc.contains("github release")
    {
        TextKey::ErrorReleaseNotFound
    } else if lc.contains("local daemon")
        || lc.contains("connect to tmated")
        || lc.contains("named pipe")
        || lc.contains("tmated.sock")
        || lc.contains("daemon not running")
    {
        TextKey::ErrorDaemonUnavailable
    } else {
        fallback
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_locale_is_english_and_toggle_switches() {
        let locale = Locale::default();
        assert_eq!(locale, Locale::En);
        assert_eq!(t(locale, TextKey::NavWorkspaces), "Workspaces");
        assert_eq!(t(locale.toggle(), TextKey::NavWorkspaces), "工作区");
    }

    #[test]
    fn english_i18n_strings_enforce_canonical_server_glossary() {
        const BANNED: &[&str] = &["node", "nodes", "machine", "machines", "peer", "peers"];
        let src = include_str!("lib.rs");
        // Extract the `match (locale, key)` body before `#[cfg(test)]`.
        let body = src.split("#[cfg(test)]").next().unwrap_or(src);
        let mut violations = Vec::new();
        let mut current_key: Option<String> = None;

        for (line_no, raw_line) in body.lines().enumerate() {
            let line = raw_line.trim();
            if let Some(rest) = line.strip_prefix("(Locale::En, TextKey::") {
                let key = rest.split(')').next().unwrap_or("").to_string();
                current_key = Some(key);
            } else if line.starts_with("(Locale::ZhCn,") {
                current_key = None;
                continue;
            }
            if let Some(ref key) = current_key {
                // Explicit user-approved copy for direction-aware newer remote peer.
                if key == "ServerStatusNewerVersion" {
                    continue;
                }
                // Inspect any quoted string literal on this line.
                let mut rest = line;
                while let Some(start) = rest.find('"') {
                    let after = &rest[start + 1..];
                    let Some(end) = after.find('"') else {
                        break;
                    };
                    let literal = &after[..end];
                    for word in literal
                        .split(|c: char| !c.is_ascii_alphanumeric())
                        .filter(|w| !w.is_empty())
                    {
                        let lc = word.to_ascii_lowercase();
                        if BANNED.contains(&lc.as_str()) {
                            violations.push(format!(
                                "line {} TextKey::{}: banned word {:?} in {:?}",
                                line_no + 1,
                                key,
                                word,
                                literal
                            ));
                        }
                    }
                    rest = &after[end + 1..];
                }
            }
        }

        assert!(
            violations.is_empty(),
            "English i18n strings must use canonical Server glossary (no Node/Machine/Peer):\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn workspace_action_errors_are_localized_by_code_without_raw_text() {
        // Every code the Self-Improve plan/launch/delete handlers return, with its message.
        const CODES: &[(&str, TextKey)] = &[
            ("invalid_request", TextKey::ErrorWorkspaceInvalidRequest),
            ("not_found", TextKey::ErrorWorkspaceNotFound),
            (
                "invalid_workspace",
                TextKey::ErrorWorkspaceNoRecordedWorktree,
            ),
            ("busy", TextKey::ErrorWorkspaceBusy),
            ("not_local_owner", TextKey::ErrorWorkspaceNotLocalOwner),
            ("shared_worktree", TextKey::ErrorWorkspaceSharedWorktree),
            ("runner_alive", TextKey::ErrorWorkspaceRunnerAlive),
            (
                "invalid_worktree_path",
                TextKey::ErrorWorkspaceInvalidTarget,
            ),
            ("invalid_branch", TextKey::ErrorWorkspaceInvalidTarget),
            ("self_evolve_delete", TextKey::ErrorWorkspaceGitFailed),
            ("self_evolve_worktree", TextKey::ErrorWorkspaceGitFailed),
            ("self_evolve_join", TextKey::ErrorWorkspaceInterrupted),
            ("runner_missing", TextKey::ErrorWorkspaceRunnerMissing),
            ("runner_spawn", TextKey::ErrorWorkspaceRunnerSpawn),
            ("store_error", TextKey::ErrorWorkspaceStorage),
            ("storage", TextKey::ErrorWorkspaceStorage),
            ("daemon_unavailable", TextKey::ErrorDaemonUnavailable),
            ("some_future_code", TextKey::ErrorWorkspaceActionGeneric),
        ];
        let raw =
            "workspace 'self-evolve-x' has no recorded Self-Evolve worktree; remove it manually";
        for locale in [Locale::En, Locale::ZhCn] {
            let generic = t(locale, TextKey::ErrorWorkspaceActionGeneric);
            for &(code, key) in CODES {
                let msg = format_workspace_action_error(locale, Some(code), raw);
                assert_eq!(msg, t(locale, key), "{locale:?} {code}");
                if key != TextKey::ErrorWorkspaceActionGeneric {
                    assert_ne!(
                        msg, generic,
                        "{locale:?} {code} fell back to the generic text"
                    );
                }
                assert!(!msg.trim().is_empty(), "{locale:?} {code}");
                if code.contains('_') {
                    assert!(!msg.contains(code), "{locale:?} leaked code {code}: {msg}");
                }
                assert!(!msg.contains("Self-Evolve"), "{locale:?} {code}: {msg}");
                if locale == Locale::ZhCn {
                    let english = msg
                        .split(|c: char| !c.is_ascii_alphabetic())
                        .filter(|w| !w.is_empty() && !matches!(*w, "Git" | "Worktree" | "Teammate"))
                        .collect::<Vec<_>>();
                    assert!(english.is_empty(), "zh-CN shows English {english:?}: {msg}");
                }
            }
        }
        assert_eq!(
            format_workspace_action_error(Locale::ZhCn, Some("invalid_workspace"), raw),
            t(Locale::ZhCn, TextKey::ErrorWorkspaceNoRecordedWorktree)
        );
        assert_eq!(
            format_workspace_action_error(Locale::ZhCn, Some("runner_alive"), raw),
            t(Locale::ZhCn, TextKey::ErrorWorkspaceRunnerAlive)
        );
        // Transport failures (no daemon code) reuse the shared classification.
        assert_eq!(
            format_workspace_action_error(
                Locale::ZhCn,
                None,
                "failed to connect to tmated named pipe"
            ),
            t(Locale::ZhCn, TextKey::ErrorDaemonUnavailable)
        );
        assert_eq!(
            format_workspace_action_error(Locale::ZhCn, None, "io error: broken"),
            t(Locale::ZhCn, TextKey::ErrorWorkspaceActionGeneric)
        );
    }

    #[test]
    fn user_facing_errors_never_expose_internal_protocol_terms() {
        const FORBIDDEN: &[&str] = &["node-", "mtls", "tmated", "mesh_join"];
        let samples = [
            "already_exists: server already exists: bmg-dev (10.238.4.56:22)",
            "tmated mesh_join failed: peer rejected join from node-9b6db7077555 (mTLS unknown peer)",
            "ssh: Could not resolve hostname foreign-024: 不知道这样的主机。",
            "Permission denied (publickey,password).",
            "ssh: connect to host 10.238.4.56 port 2224: Connection refused",
            "ssh: connect to host 10.238.4.56 port 2224: Connection timed out",
            "remote tmated failed to start: incompatible database schema version 12",
            "tmated installed but did not become ready; tmated.log: panic at line 42",
            "protocol mismatch: unknown variant `hello_ack` from node-1234",
            "GitHub release returned 404 for linux-x86_64",
            "failed to connect to tmated named pipe",
            "unrecognized internal RPC failure on node-deadbeef over mTLS mesh_join in tmated",
        ];

        for locale in [Locale::En, Locale::ZhCn] {
            for raw in samples {
                let msg = format_user_facing_error(locale, raw);
                let lc = msg.to_ascii_lowercase();
                assert!(!msg.trim().is_empty(), "empty friendly error for {raw:?}");
                for term in FORBIDDEN {
                    assert!(
                        !lc.contains(term),
                        "user-facing error ({locale:?}) leaked internal term {term:?}: {msg:?} (raw={raw:?})"
                    );
                }
            }
        }

        // Spot-check specific classifications.
        assert_eq!(
            format_user_facing_error(
                Locale::ZhCn,
                "peer rejected join: node-9b6db7077555 mTLS mesh_join"
            ),
            "该服务器未与本机配对，请重新连接。"
        );
        assert_eq!(
            format_user_facing_error(
                Locale::ZhCn,
                "ssh: Could not resolve hostname foreign-024: 不知道这样的主机。"
            ),
            "无法解析服务器主机名，请检查地址是否正确。"
        );
        assert_eq!(
            format_user_facing_error(Locale::En, "Permission denied (publickey)."),
            "SSH authentication failed. Add an SSH key or enable ssh-agent (password prompts are not supported)."
        );
        assert_eq!(
            format_user_facing_error(Locale::En, "Permission denied, please try again."),
            t(Locale::En, TextKey::ErrorSshAuthFailed)
        );
        assert_eq!(
            format_user_facing_error(
                Locale::En,
                "ssh mkdir failed: mkdir: cannot create directory '/opt/tmate': Permission denied"
            ),
            t(Locale::En, TextKey::ErrorRemoteInstallPermission)
        );
        assert_eq!(
            format_user_facing_error(
                Locale::ZhCn,
                "scp failed: /usr/local/bin/tmated: Permission denied"
            ),
            t(Locale::ZhCn, TextKey::ErrorRemoteInstallPermission)
        );
        assert_eq!(
            format_user_facing_error(Locale::En, "scp failed: /opt/tmate: Read-only file system"),
            t(Locale::En, TextKey::ErrorRemoteInstallPermission)
        );
        // Prefixes `ssh mkdir failed:` / `scp failed:` must NOT swallow auth, timeout,
        // connection-closed, or ENOSPC errors.
        assert_eq!(
            format_user_facing_error(
                Locale::En,
                "ssh mkdir failed: Permission denied (publickey)."
            ),
            t(Locale::En, TextKey::ErrorSshAuthFailed)
        );
        assert_eq!(
            format_user_facing_error(
                Locale::En,
                "ssh mkdir failed: ssh: connect to host 10.0.0.1 port 22: Connection timed out"
            ),
            t(Locale::En, TextKey::ErrorConnectionTimeout)
        );
        assert_eq!(
            format_user_facing_error(
                Locale::En,
                "scp failed: Connection closed by 10.0.0.1 port 22"
            ),
            t(Locale::En, TextKey::ErrorConnectionRefused)
        );
        assert_eq!(
            format_user_facing_error(Locale::En, "scp failed: No space left on device"),
            t(Locale::En, TextKey::ErrorConnectGeneric)
        );
        // Generic non-auth permission denied without mkdir/scp must NOT be misclassified as SSH auth.
        assert_ne!(
            format_user_facing_error(Locale::En, "open /var/run/foo: permission denied"),
            t(Locale::En, TextKey::ErrorSshAuthFailed)
        );
        // Update failures fall back to an update-specific generic message rather than connect copy.
        assert_eq!(
            format_user_facing_update_error(Locale::En, "unexpected checksum mismatch on node-1"),
            t(Locale::En, TextKey::ErrorUpdateGeneric)
        );
        assert_eq!(
            format_user_facing_update_error(Locale::ZhCn, "unexpected checksum mismatch on node-1"),
            t(Locale::ZhCn, TextKey::ErrorUpdateGeneric)
        );
    }
}
