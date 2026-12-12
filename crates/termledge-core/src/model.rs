use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowTint {
    #[default]
    Slate,
    Midnight,
    Forest,
    Charcoal,
    Espresso,
    Plum,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceProfile {
    pub id: String,
    pub name: String,
    pub badge_color: String,
    pub window_tint: WindowTint,
    pub theme_override: Option<String>,
    pub bg_image_override: Option<String>,
    pub sync_target: Option<String>,
    pub sort_order: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    Ssh,
    Serial,
    Local,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EnvTag {
    #[default]
    None,
    Prod,
    Staging,
    Dev,
    Custom { label: String, color_idx: u8 },
}

impl EnvTag {
    pub fn label(&self) -> &str {
        match self {
            Self::None => "",
            Self::Prod => "prod",
            Self::Staging => "staging",
            Self::Dev => "dev",
            Self::Custom { label, .. } => label.as_str(),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProxyConfig {
    #[default]
    None,
    JumpHost {
        /// Either a saved host ID or a `user@host:port` spec.
        target: String,
    },
    Http {
        host: String,
        port: u16,
        username: Option<String>,
        password: Option<String>,
    },
    Socks5 {
        host: String,
        port: u16,
        username: Option<String>,
        password: Option<String>,
    },
}

impl std::fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::JumpHost { target } => f
                .debug_struct("JumpHost")
                .field("target", target)
                .finish(),
            Self::Http {
                host,
                port,
                username,
                password,
            } => f
                .debug_struct("Http")
                .field("host", host)
                .field("port", port)
                .field("username", username)
                .field("password", &password.as_ref().map(|_| "[REDACTED]"))
                .finish(),
            Self::Socks5 {
                host,
                port,
                username,
                password,
            } => f
                .debug_struct("Socks5")
                .field("host", host)
                .field("port", port)
                .field("username", username)
                .field("password", &password.as_ref().map(|_| "[REDACTED]"))
                .finish(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialParity {
    None,
    Odd,
    Even,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialFlowControl {
    None,
    Software,
    Hardware,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerialConfig {
    pub port_name: String,
    pub baud_rate: u32,
    pub data_bits: u8,
    pub stop_bits: u8,
    pub parity: SerialParity,
    pub flow_control: SerialFlowControl,
}

impl Default for SerialConfig {
    fn default() -> Self {
        Self {
            port_name: String::new(),
            baud_rate: 115_200,
            data_bits: 8,
            stop_bits: 1,
            parity: SerialParity::None,
            flow_control: SerialFlowControl::None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Host {
    pub id: String,
    pub workspace_id: String,
    pub folder: Option<String>,
    pub name: String,
    pub protocol: Protocol,
    pub hostname: String,
    pub port: u16,
    pub username: String,
    pub identity_file: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    pub proxy: ProxyConfig,
    pub keepalive_secs: u16,
    pub serial: Option<SerialConfig>,
    pub env_tag: EnvTag,
    /// Auto-detected OS identifier from `/etc/os-release` or `uname -s` (e.g. `ubuntu`, `debian`, `proxmox`).
    pub os_id: Option<String>,
    pub os_pretty_name: Option<String>,
    pub icon_override: Option<String>,
    pub last_remote_dir: Option<String>,
    pub last_local_dir: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Host")
            .field("id", &self.id)
            .field("workspace_id", &self.workspace_id)
            .field("folder", &self.folder)
            .field("name", &self.name)
            .field("protocol", &self.protocol)
            .field("hostname", &self.hostname)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("identity_file", &self.identity_file)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("proxy", &self.proxy)
            .field("keepalive_secs", &self.keepalive_secs)
            .field("serial", &self.serial)
            .field("env_tag", &self.env_tag)
            .field("os_id", &self.os_id)
            .field("os_pretty_name", &self.os_pretty_name)
            .field("icon_override", &self.icon_override)
            .field("last_remote_dir", &self.last_remote_dir)
            .field("last_local_dir", &self.last_local_dir)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

impl Host {
    pub fn effective_icon_id(&self) -> &str {
        if let Some(ref ov) = self.icon_override
            && !ov.is_empty()
        {
            return ov.as_str();
        }
        match self.protocol {
            Protocol::Local => "terminal",
            Protocol::Serial => "serial",
            Protocol::Ssh => self.os_id.as_deref().unwrap_or("server"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TunnelKind {
    Local,
    Remote,
    Dynamic,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelConfig {
    /// Last content edit in Unix microseconds. Zero identifies a pre-0.1.1 record.
    #[serde(default)]
    pub updated_at_us: i64,
    pub id: String,
    pub host_id: String,
    pub kind: TunnelKind,
    pub bind_addr: String,
    pub bind_port: u16,
    pub target_host: String,
    pub target_port: u16,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snippet {
    /// Last content edit in Unix microseconds. Zero identifies a pre-0.1.1 record.
    #[serde(default)]
    pub updated_at_us: i64,
    pub id: String,
    /// `None` means shared across all workspaces.
    pub workspace_id: Option<String>,
    pub name: String,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnownHostEntry {
    pub host_port: String,
    pub key_type: String,
    pub fingerprint: String,
    pub first_seen_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    System,
    Light,
    #[default]
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LayoutMode {
    #[default]
    Flush,
    Islands,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ToolPanelPlacement {
    #[default]
    Sidebar,
    Modal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CursorStyle {
    #[default]
    Block,
    Bar,
    Underline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundFit {
    #[default]
    Cover,
    Contain,
    Center,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub active_workspace_id: String,
    pub theme_mode: ThemeMode,
    pub dark_theme_id: String,
    pub light_theme_id: String,
    pub layout_mode: LayoutMode,
    pub tool_panels: ToolPanelPlacement,
    pub font_family: String,
    pub font_size: u16,
    pub line_height: f32,
    pub cursor_style: CursorStyle,
    pub cursor_blink: bool,
    pub window_opacity: f32,
    pub window_blur: bool,
    pub bg_image_path: Option<String>,
    pub bg_image_opacity: f32,
    pub bg_image_fit: BackgroundFit,
    pub restore_tabs: bool,
    pub confirm_close: bool,
    pub default_shell: String,
    pub scrollback_lines: u32,
    pub copy_on_select: bool,
    pub default_keepalive_secs: u16,
    pub auto_reconnect: bool,
    pub confirm_multiline_paste: bool,
    pub use_system_titlebar: bool,
    pub default_local_dir: String,
    pub transfer_concurrency: u16,
    pub default_bind_addr: String,
    pub vault_auto_lock_mins: u16,
    pub vault_use_keychain: bool,
    pub sftp_open_in_tab: bool,
    pub hosts_grid_view: bool,
    pub explorer_follow_cwd: bool,
    pub show_terminal_progress: bool,
    pub terminal_alert_question: bool,
    pub terminal_alert_error: bool,
    /// 0 = Slow, 1 = Normal, 2 = Fast, 3 = Still
    pub terminal_alert_speed: u8,
    /// Seconds to display the yellow question flash (0 = until user input).
    pub terminal_alert_question_secs: u16,
    /// Seconds to display the red error wave (0 = until user input).
    pub terminal_alert_error_secs: u16,
    /// Automatically check GitHub Releases for newer versions on startup.
    pub auto_check_updates: bool,
}

fn default_mono_font() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "Menlo"
    }
    #[cfg(target_os = "windows")]
    {
        "Cascadia Mono"
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "JetBrains Mono"
    }
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            active_workspace_id: "ws-personal".to_string(),
            theme_mode: ThemeMode::Dark,
            dark_theme_id: "dark-copper".to_string(),
            light_theme_id: "light-copper".to_string(),
            layout_mode: LayoutMode::Flush,
            tool_panels: ToolPanelPlacement::Sidebar,
            font_family: default_mono_font().to_string(),
            font_size: 13,
            line_height: 1.3,
            cursor_style: CursorStyle::Block,
            cursor_blink: false,
            window_opacity: 1.0,
            window_blur: false,
            bg_image_path: None,
            bg_image_opacity: 0.30,
            bg_image_fit: BackgroundFit::Cover,
            restore_tabs: true,
            confirm_close: true,
            default_shell: String::new(),
            scrollback_lines: 10_000,
            copy_on_select: false,
            default_keepalive_secs: 30,
            auto_reconnect: true,
            confirm_multiline_paste: true,
            use_system_titlebar: false,
            default_local_dir: String::new(),
            transfer_concurrency: 2,
            default_bind_addr: "127.0.0.1".to_string(),
            vault_auto_lock_mins: 15,
            vault_use_keychain: false,
            sftp_open_in_tab: false,
            hosts_grid_view: false,
            explorer_follow_cwd: true,
            show_terminal_progress: true,
            terminal_alert_question: true,
            terminal_alert_error: true,
            terminal_alert_speed: 1,
            terminal_alert_question_secs: 10,
            terminal_alert_error_secs: 10,
            auto_check_updates: true,
        }
    }
}
