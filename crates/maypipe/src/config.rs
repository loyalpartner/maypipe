//! User configuration: `$XDG_CONFIG_HOME/maypipe/config.toml`, by default under `~/.config`.
//! Without the file, defaults are used throughout.

use std::{
    fmt, io,
    path::{Path, PathBuf},
};

use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};

use crate::{
    i18n::{pick, tr},
    remote::app_info,
};

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub display: Display,
    pub scroll: Scroll,
    pub border: Border,
    pub watermark: Watermark,
    pub clipboard: Clipboard,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Display {
    /// Has the remote side draw for a regular screen instead of Retina: a quarter of the pixels,
    /// smoother on slow networks, with less crisp text.
    pub low_resolution: bool,
}

impl Display {
    /// The scale remote programs should draw at when the screen's scale is `screen`.
    pub fn remote_scale(&self, screen: f64) -> i32 {
        if self.low_resolution {
            1
        } else {
            screen.ceil() as i32
        }
    }
}

/// The part the remote side may change at any time on WebSocket connections. Takes precedence over
/// the config file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Appearance {
    border: Border,
    watermark: Watermark,
    /// Missing on older servers
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clipboard: Option<Clipboard>,
}

impl Appearance {
    /// Written by the main process and read by display processes with [`Self::load`].
    pub fn save(&self, path: &Path) {
        let data = serde_json::to_vec(self).expect("only plain fields");
        if let Err(err) = app_info::save(path, &data) {
            tracing::warn!("failed to save the window appearance: {err}");
        }
    }

    pub fn load(path: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Scroll {
    /// Trackpad scroll multiplier; 1 is the default speed.
    #[serde(deserialize_with = "scroll_speed")]
    pub trackpad_speed: f64,
}

/// A colored border around windows, to tell them from local ones.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Border {
    pub enabled: bool,
    pub color: Color,
    #[serde(deserialize_with = "border_width")]
    pub width: f64,
}

/// The remote host name in the bottom-right corner of windows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Watermark {
    pub enabled: bool,
    #[serde(deserialize_with = "opacity")]
    pub opacity: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Clipboard {
    /// Files copied together are sent on paste without asking if their total size is within this
    /// limit.
    pub auto_transfer_limit: ByteSize,
    /// How many days sent files stay in the cache directories on both sides. Expired ones are
    /// deleted the next time files are sent.
    #[serde(deserialize_with = "keep_days")]
    pub keep_days: u32,
}

impl Default for Clipboard {
    fn default() -> Self {
        Self { auto_transfer_limit: ByteSize(2_000_000), keep_days: 7 }
    }
}

/// A number of bytes, written as `"2MB"`. As in Finder, 1 KB is 1000 bytes.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct ByteSize(pub u64);

const SIZE_UNITS: [(&str, u64); 4] = [("GB", 1_000_000_000), ("MB", 1_000_000), ("KB", 1000), ("B", 1)];

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (unit, size) = SIZE_UNITS.into_iter().find(|(_, size)| self.0 >= *size).unwrap_or(("B", 1));
        let tenths = self.0.saturating_mul(10) / size;
        match tenths % 10 {
            0 => write!(f, "{} {unit}", tenths / 10),
            tenth => write!(f, "{}.{tenth} {unit}", tenths / 10),
        }
    }
}

impl Serialize for ByteSize {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{}B", self.0))
    }
}

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let upper = text.trim().to_uppercase();
        let (number, unit) = SIZE_UNITS
            .iter()
            .find_map(|(name, size)| Some((upper.strip_suffix(name)?, *size)))
            .unwrap_or((&upper, 1));
        match number.trim().parse::<f64>() {
            Ok(number) if number.is_finite() && number >= 0.0 => Ok(Self((number * unit as f64) as u64)),
            _ => Err(D::Error::custom(tr!(
                "unknown size \"{text}\"; write something like \"2MB\", or \"0\" to always ask",
                "不认识大小 \"{text}\"，可以写 \"2MB\"，\"0\" 表示每次都问"
            ))),
        }
    }
}

/// Red, green and blue, from 0 to 1.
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

/// Vivid colors that can be given by name.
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
                let names = NAMED_COLORS.map(|(name, _)| name).join(pick(", ", "、"));
                D::Error::custom(tr!(
                    "unknown color \"{text}\"; use \"#rrggbb\" or one of {names}",
                    "不认识颜色 \"{text}\"，可以写 \"#rrggbb\" 或 {names}"
                ))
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

fn keep_days<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    in_range(deserializer, 1, 365)
}

fn in_range<'de, D, T>(deserializer: D, min: T, max: T) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + PartialOrd + fmt::Display + Copy,
{
    let value = T::deserialize(deserializer)?;
    if (min..=max).contains(&value) {
        Ok(value)
    } else {
        Err(D::Error::custom(tr!(
            "must be between {min} and {max}, not {value}",
            "要在 {min} 到 {max} 之间，不能是 {value}"
        )))
    }
}

impl Config {
    /// Returns whether the border or the watermark changed.
    pub fn set_appearance(&mut self, new: Appearance) -> bool {
        if let Some(clipboard) = new.clipboard {
            self.clipboard = clipboard;
        }
        let changed = self.border != new.border || self.watermark != new.watermark;
        (self.border, self.watermark) = (new.border, new.watermark);
        changed
    }

    pub fn load() -> Result<Self, String> {
        let Some(path) = path() else { return Ok(Self::default()) };
        let at = |err: &dyn std::fmt::Display| {
            tr!("configuration file {}: {err}", "配置文件 {}: {err}", path.display())
        };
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

        let text = text.replacen('{', r#"{"clipboard":{"auto_transfer_limit":"5MB"},"#, 1);
        let appearance: Appearance = serde_json::from_str(&text).unwrap();
        let copy = serde_json::from_str(&serde_json::to_string(&appearance).unwrap()).unwrap();
        assert!(!config.set_appearance(copy));
        assert_eq!(config.clipboard, Clipboard { auto_transfer_limit: ByteSize(5_000_000), keep_days: 7 });
    }

    #[test]
    fn sizes_have_units() {
        let limit = |text: &str| {
            parse(&format!("[clipboard]\nauto_transfer_limit = \"{text}\""))
                .map(|c| c.clipboard.auto_transfer_limit.0)
        };
        assert_eq!(parse("").unwrap().clipboard.auto_transfer_limit.0, 2_000_000);
        let sizes = ["0", "1.5 mb", "20MB", "3KB", "1GB"].map(|text| limit(text).unwrap());
        assert_eq!(sizes, [0, 1_500_000, 20_000_000, 3000, 1_000_000_000]);
        assert!(limit("-1MB").is_err() && limit("huge").is_err() && limit("").is_err());
        let shown = [0, 999, 35_240_000, 2_000_000, 1_000_000_000].map(|size| ByteSize(size).to_string());
        assert_eq!(shown, ["0 B", "999 B", "35.2 MB", "2 MB", "1 GB"]);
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
            "[clipboard]\nkeep_days = 0",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }
}
