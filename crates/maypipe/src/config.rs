//! 用户配置：`$XDG_CONFIG_HOME/maypipe/config.toml`，默认在 `~/.config` 下。没有文件就全用默认值。

use std::{
    io,
    path::{Path, PathBuf},
};

use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};

use crate::remote::app_info;

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub display: Display,
    pub scroll: Scroll,
    pub border: Border,
    pub watermark: Watermark,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Display {
    /// 让远端按普通屏幕画，不用 Retina：像素只有四分之一，网络慢时更流畅，文字没那么锐利。
    pub low_resolution: bool,
}

impl Display {
    /// 屏幕倍率为 `screen` 时，让远端程序按几倍画。
    pub fn remote_scale(&self, screen: f64) -> i32 {
        if self.low_resolution {
            1
        } else {
            screen.ceil() as i32
        }
    }
}

/// 用 WebSocket 连接时，远端可以随时改的部分，优先于配置文件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Appearance {
    border: Border,
    watermark: Watermark,
}

impl Appearance {
    /// 主进程写，显示进程用 [`Self::load`] 读。
    pub fn save(&self, path: &Path) {
        let data = serde_json::to_vec(self).expect("都是普通字段");
        if let Err(err) = app_info::save(path, &data) {
            tracing::warn!("保存窗口外观失败: {err}");
        }
    }

    pub fn load(path: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Scroll {
    /// 触控板滚动的倍数，1 为默认速度。
    #[serde(deserialize_with = "scroll_speed")]
    pub trackpad_speed: f64,
}

/// 窗口四周的彩色边框，用来和本地窗口区分。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Border {
    pub enabled: bool,
    pub color: Color,
    #[serde(deserialize_with = "border_width")]
    pub width: f64,
}

/// 窗口右下角的远端主机名。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Watermark {
    pub enabled: bool,
    #[serde(deserialize_with = "opacity")]
    pub opacity: f64,
}

/// 红、绿、蓝，0 到 1。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Color(pub [f64; 3]);

impl Default for Scroll {
    fn default() -> Self {
        Self { trackpad_speed: 1.0 }
    }
}

impl Default for Border {
    fn default() -> Self {
        Self { enabled: false, color: Color::rgb(0xff2d9b), width: 3.0 }
    }
}

impl Default for Watermark {
    fn default() -> Self {
        Self { enabled: false, opacity: 0.6 }
    }
}

impl Color {
    fn rgb(hex: u32) -> Self {
        let channel = |shift: u32| ((hex >> shift) & 0xff) as f64 / 255.0;
        Self([channel(16), channel(8), channel(0)])
    }
}

/// 可以直接写名字的几种醒目颜色。
const NAMED_COLORS: [(&str, u32); 8] = [
    ("red", 0xff2d2d),
    ("orange", 0xff8a00),
    ("yellow", 0xffd60a),
    ("green", 0x1ed760),
    ("cyan", 0x00d5ff),
    ("blue", 0x1677ff),
    ("purple", 0xa855ff),
    ("pink", 0xff2d9b),
];

impl Serialize for Color {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let [r, g, b] = self.0.map(|channel| (channel * 255.0).round() as u8);
        serializer.collect_str(&format_args!("#{r:02x}{g:02x}{b:02x}"))
    }
}

impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if let Some((_, hex)) = NAMED_COLORS.iter().find(|(name, _)| *name == text) {
            return Ok(Self::rgb(*hex));
        }
        text.strip_prefix('#')
            .filter(|hex| hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .map(Self::rgb)
            .ok_or_else(|| {
                let names = NAMED_COLORS.map(|(name, _)| name).join("、");
                D::Error::custom(format!("不认识颜色 \"{text}\"，可以写 \"#rrggbb\" 或 {names}"))
            })
    }
}

fn scroll_speed<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    in_range(deserializer, 0.1, 10.0)
}

fn border_width<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    in_range(deserializer, 1.0, 20.0)
}

fn opacity<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    in_range(deserializer, 0.0, 1.0)
}

fn in_range<'de, D: Deserializer<'de>>(deserializer: D, min: f64, max: f64) -> Result<f64, D::Error> {
    let value = f64::deserialize(deserializer)?;
    if (min..=max).contains(&value) {
        Ok(value)
    } else {
        Err(D::Error::custom(format!("要在 {min} 到 {max} 之间，不能是 {value}")))
    }
}

impl Config {
    /// 返回是否有变化。
    pub fn set_appearance(&mut self, new: Appearance) -> bool {
        let changed = self.border != new.border || self.watermark != new.watermark;
        (self.border, self.watermark) = (new.border, new.watermark);
        changed
    }

    pub fn load() -> Result<Self, String> {
        let Some(path) = path() else { return Ok(Self::default()) };
        let at = |err: &dyn std::fmt::Display| format!("配置文件 {}: {err}", path.display());
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).map_err(|err| at(&err)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(at(&err)),
        }
    }
}

fn path() -> Option<PathBuf> {
    let absolute = |name| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let base = absolute("XDG_CONFIG_HOME").or_else(|| Some(absolute("HOME")?.join(".config")))?;
    Some(base.join("maypipe/config.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Config, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn everything_is_off_by_default() {
        let config = parse("").unwrap();
        assert_eq!(config, Config::default());
        assert!(!config.border.enabled && !config.watermark.enabled);
    }

    #[test]
    fn unset_fields_keep_their_defaults() {
        let config =
            parse("[border]\nenabled = true\ncolor = \"#FF8000\"\nwidth = 2\n[watermark]\nenabled = true")
                .unwrap();
        assert_eq!(config.border, Border { enabled: true, color: Color::rgb(0xff8000), width: 2.0 });
        assert_eq!(config.watermark, Watermark { enabled: true, ..Default::default() });
    }

    #[test]
    fn low_resolution_ignores_retina() {
        let scales = |text| [1.0, 1.5, 2.0].map(|s| parse(text).unwrap().display.remote_scale(s));
        assert_eq!(scales(""), [1, 2, 2]);
        assert_eq!(scales("[display]\nlow_resolution = true"), [1, 1, 1]);
    }

    #[test]
    fn appearance_from_the_web_page() {
        let text = r##"{"border":{"enabled":true,"color":"#ff8a00","width":4},"watermark":{"enabled":false,"opacity":0.5}}"##;
        let appearance: Appearance = serde_json::from_str(text).unwrap();
        let copy = serde_json::from_str(&serde_json::to_string(&appearance).unwrap()).unwrap();
        assert_eq!(appearance, copy);
        let mut config = Config::default();
        assert!(config.set_appearance(appearance));
        assert!(!config.set_appearance(copy));
        assert_eq!(config.border, Border { enabled: true, color: Color::rgb(0xff8a00), width: 4.0 });
    }

    #[test]
    fn colors_can_be_named() {
        let config = parse("[border]\ncolor = \"orange\"").unwrap();
        assert_eq!(config.border.color, Color::rgb(0xff8a00));
    }

    #[test]
    fn mistakes_are_reported() {
        for text in [
            "[border]\ncolour = \"#ffffff\"",
            "[border]\ncolor = \"reddish\"",
            "[border]\ncolor = \"#+12345\"",
            "[border]\nwidth = 0",
            "[scroll]\ntrackpad_speed = 0",
            "[watermark]\nopacity = 1.5",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }
}
