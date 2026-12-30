use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::DomainError;

macro_rules! int_enum {
    ($name:ident { $($variant:ident = $val:expr),+ $(,)? }, default = $default:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(i32)]
        pub enum $name {
            $(
                $variant = $val,
            )+
        }

        impl Default for $name {
            fn default() -> Self {
                Self::$default
            }
        }

        impl $name {
            pub fn from_i32(v: i32) -> Self {
                match v {
                    $($val => Self::$variant,)+
                    _ => Self::$default,
                }
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_i32(*self as i32)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                #[derive(Deserialize)]
                #[serde(untagged)]
                enum Raw {
                    Int(i32),
                    Str(String),
                }
                match Raw::deserialize(deserializer)? {
                    Raw::Int(v) => Ok(Self::from_i32(v)),
                    Raw::Str(s) => {
                        let lower = s.to_ascii_lowercase();
                        $(
                            if lower == stringify!($variant).to_ascii_lowercase() {
                                return Ok(Self::$variant);
                            }
                        )+
                        Ok(Self::$default)
                    }
                }
            }
        }
    };
}

int_enum!(ResolutionMode { FitWindow = 0, Fixed = 1, FullScreen = 2 }, default = FitWindow);
int_enum!(ExperiencePreset { Auto = 0, Modem = 1, LowBroadband = 2, HighBroadband = 3, Lan = 4 }, default = Auto);
int_enum!(AudioRedirection { PlayOnThisComputer = 0, PlayOnRemoteComputer = 1, DoNotPlay = 2 }, default = PlayOnThisComputer);
int_enum!(KeyboardHookMode { OnFullScreen = 0, OnRemote = 1, OnLocal = 2 }, default = OnFullScreen);

fn default_fixed_width() -> u32 { 1280 }
fn default_fixed_height() -> u32 { 720 }
fn default_color_depth() -> u8 { 32 }
fn default_true() -> bool { true }
fn default_font_family() -> String { "Cascadia Mono".to_string() }
fn default_font_size() -> u16 { 13 }

/// 与原 .NET `ServerSettings` 100% JSON 兼容（camelCase + 枚举整型序列化）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ServerSettings {
    #[serde(default)]
    pub resolution_mode: ResolutionMode,
    #[serde(default = "default_fixed_width")]
    pub fixed_width: u32,
    #[serde(default = "default_fixed_height")]
    pub fixed_height: u32,
    #[serde(default = "default_color_depth")]
    pub color_depth: u8,
    #[serde(default = "default_true")]
    pub smart_sizing: bool,
    #[serde(default)]
    pub color_tag: Option<String>,

    #[serde(default)]
    pub experience: ExperiencePreset,
    #[serde(default = "default_true")]
    pub disable_wallpaper: bool,
    #[serde(default = "default_true")]
    pub disable_full_window_drag: bool,
    #[serde(default = "default_true")]
    pub disable_menu_animations: bool,
    #[serde(default)]
    pub disable_themes: bool,
    #[serde(default)]
    pub disable_font_smoothing: bool,
    #[serde(default)]
    pub disable_desktop_composition: bool,
    /// 红线 #8：默认关闭位图持久化缓存，防止非托管内存暴涨。
    #[serde(default)]
    pub bitmap_persistence: bool,

    #[serde(default = "default_true")]
    pub redirect_clipboard: bool,
    #[serde(default)]
    pub redirect_drives: bool,
    #[serde(default)]
    pub redirect_printers: bool,
    #[serde(default)]
    pub redirect_smart_cards: bool,
    #[serde(default)]
    pub redirect_microphone: bool,
    #[serde(default)]
    pub audio: AudioRedirection,

    #[serde(default)]
    pub keyboard: KeyboardHookMode,
    #[serde(default)]
    pub connect_to_administer_server: bool,

    #[serde(default = "default_font_family")]
    pub terminal_font_family: String,
    #[serde(default = "default_font_size")]
    pub terminal_font_size: u16,
    #[serde(default)]
    pub terminal_background: Option<String>,
    #[serde(default)]
    pub ssh_proxy_host: Option<String>,
    #[serde(default)]
    pub ssh_proxy_port: u16,
    /// 保留 KRP 等协议扩展配置，防止 `ServerSettings::parse().serialize()` 往返丢失字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub krp: Option<serde_json::Value>,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            resolution_mode: ResolutionMode::FitWindow,
            fixed_width: 1280,
            fixed_height: 720,
            color_depth: 32,
            smart_sizing: true,
            color_tag: None,
            experience: ExperiencePreset::Auto,
            disable_wallpaper: true,
            disable_full_window_drag: true,
            disable_menu_animations: true,
            disable_themes: false,
            disable_font_smoothing: false,
            disable_desktop_composition: false,
            bitmap_persistence: false,
            redirect_clipboard: true,
            redirect_drives: false,
            redirect_printers: false,
            redirect_smart_cards: false,
            redirect_microphone: false,
            audio: AudioRedirection::PlayOnThisComputer,
            keyboard: KeyboardHookMode::OnFullScreen,
            connect_to_administer_server: false,
            terminal_font_family: "Cascadia Mono".to_string(),
            terminal_font_size: 13,
            terminal_background: None,
            ssh_proxy_host: None,
            ssh_proxy_port: 0,
            krp: None,
        }
    }
}

impl ServerSettings {
    pub fn parse(json: Option<&str>) -> Self {
        let Some(raw) = json.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::default();
        };
        serde_json::from_str(raw).unwrap_or_default()
    }

    pub fn serialize(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }

    pub fn validate(&self) -> Result<(), DomainError> {
        if !matches!(self.color_depth, 8 | 15 | 16 | 24 | 32) {
            return Err(DomainError::Validation("颜色深度只支持 8/15/16/24/32 位。".into()));
        }
        if !(200..=8192).contains(&self.fixed_width) || !(200..=8192).contains(&self.fixed_height) {
            return Err(DomainError::Validation("固定分辨率宽高必须在 200–8192 之间。".into()));
        }
        Ok(())
    }

    /// 按 MS-RDPBCGR / FreeRDP 3 `PERF_*` 位定义计算性能标志：
    /// - `0x01`: PERF_DISABLE_WALLPAPER
    /// - `0x02`: PERF_DISABLE_FULLWINDOWDRAG
    /// - `0x04`: PERF_DISABLE_MENUANIMATIONS
    /// - `0x08`: PERF_DISABLE_THEMING
    /// - `0x80`: PERF_ENABLE_FONT_SMOOTHING（正向启用位）
    /// - `0x100`: PERF_ENABLE_DESKTOP_COMPOSITION（正向启用位）
    pub fn compute_performance_flags(&self) -> u32 {
        let mut flags = 0u32;
        if self.disable_wallpaper { flags |= 0x01; }
        if self.disable_full_window_drag { flags |= 0x02; }
        if self.disable_menu_animations { flags |= 0x04; }
        if self.disable_themes { flags |= 0x08; }
        if !self.disable_font_smoothing { flags |= 0x80; }
        if !self.disable_desktop_composition { flags |= 0x100; }
        flags
    }
}
