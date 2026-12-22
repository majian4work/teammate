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
    NavCredentials,
    NavSettings,
    ImproveTeammate,
    NewSession,
    ByWorkspace,
    ByServer,
    TabFiles,
    TabChanges,
    TabEnv,
    TerminalDrawer,
    SwitchServer,
    RemoteVerify,
    AddServer,
    SetupServer,
    PathAliasesAndVenvs,
    DynamicCredentialsTitle,
    DynamicCredentialsNote,
    CustomCredentialsTitle,
    CustomCredentialsNote,
    AutoCheckpointSetting,
    AutoCheckpointOffNote,
    LanguageSetting,
    ManualFallbackTitle,
    StatusOnline,
    StatusNotInitialized,
    StatusOffline,
    StatusUpgrading,
}

pub fn t(locale: Locale, key: TextKey) -> &'static str {
    match (locale, key) {
        (Locale::En, TextKey::AppTitle) => "Teammate",
        (Locale::ZhCn, TextKey::AppTitle) => "Teammate",

        (Locale::En, TextKey::NavSessions) => "Sessions",
        (Locale::ZhCn, TextKey::NavSessions) => "会话",

        (Locale::En, TextKey::NavNeedsYou) => "Needs You",
        (Locale::ZhCn, TextKey::NavNeedsYou) => "待你处理",

        (Locale::En, TextKey::NavPullRequests) => "Pull Requests",
        (Locale::ZhCn, TextKey::NavPullRequests) => "拉取请求 (PR)",

        (Locale::En, TextKey::NavBots) => "Bots & Rules",
        (Locale::ZhCn, TextKey::NavBots) => "自动化 Bot",

        (Locale::En, TextKey::NavServers) => "Servers",
        (Locale::ZhCn, TextKey::NavServers) => "服务器",

        (Locale::En, TextKey::NavCredentials) => "Credentials",
        (Locale::ZhCn, TextKey::NavCredentials) => "凭据管理",

        (Locale::En, TextKey::NavSettings) => "Settings",
        (Locale::ZhCn, TextKey::NavSettings) => "设置",

        (Locale::En, TextKey::ImproveTeammate) => "Improve Teammate…",
        (Locale::ZhCn, TextKey::ImproveTeammate) => "改进 Teammate…",

        (Locale::En, TextKey::NewSession) => "New session",
        (Locale::ZhCn, TextKey::NewSession) => "新建会话",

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

        (Locale::En, TextKey::SwitchServer) => "Switch server…",
        (Locale::ZhCn, TextKey::SwitchServer) => "切换服务器…",

        (Locale::En, TextKey::RemoteVerify) => "Remote verify…",
        (Locale::ZhCn, TextKey::RemoteVerify) => "远程验证…",

        (Locale::En, TextKey::AddServer) => "Add server…",
        (Locale::ZhCn, TextKey::AddServer) => "添加服务器…",

        (Locale::En, TextKey::SetupServer) => "Setup / Connect…",
        (Locale::ZhCn, TextKey::SetupServer) => "安装 / 连接…",

        (Locale::En, TextKey::PathAliasesAndVenvs) => "Path Aliases & Local Venvs",
        (Locale::ZhCn, TextKey::PathAliasesAndVenvs) => "本地路径别名与虚拟环境",

        (Locale::En, TextKey::DynamicCredentialsTitle) => "Dynamic / External Credentials",
        (Locale::ZhCn, TextKey::DynamicCredentialsTitle) => "动态 / 外部凭据",

        (Locale::En, TextKey::DynamicCredentialsNote) => {
            "Toggle On/Off and confirmation policy only. Key/token contents are never read or stored."
        }
        (Locale::ZhCn, TextKey::DynamicCredentialsNote) => {
            "仅管理转发开关与确认策略，不读取、不展示、不存储凭据内容。"
        }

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

        (Locale::En, TextKey::LanguageSetting) => "Interface Language",
        (Locale::ZhCn, TextKey::LanguageSetting) => "界面语言",

        (Locale::En, TextKey::ManualFallbackTitle) => "Automatic GitHub Releases download failed — Manual setup commands",
        (Locale::ZhCn, TextKey::ManualFallbackTitle) => "自动从 GitHub Releases 下载失败 — 请使用以下手动安装指令",

        (Locale::En, TextKey::StatusOnline) => "Online",
        (Locale::ZhCn, TextKey::StatusOnline) => "在线",

        (Locale::En, TextKey::StatusNotInitialized) => "Not initialized",
        (Locale::ZhCn, TextKey::StatusNotInitialized) => "未初始化",

        (Locale::En, TextKey::StatusOffline) => "Offline",
        (Locale::ZhCn, TextKey::StatusOffline) => "离线",

        (Locale::En, TextKey::StatusUpgrading) => "Upgrading",
        (Locale::ZhCn, TextKey::StatusUpgrading) => "升级中",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_locale_is_english_and_toggle_switches() {
        let locale = Locale::default();
        assert_eq!(locale, Locale::En);
        assert_eq!(t(locale, TextKey::NavSessions), "Sessions");
        assert_eq!(t(locale.toggle(), TextKey::NavSessions), "会话");
    }
}
