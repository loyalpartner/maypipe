//! Text shown to the user follows the Mac's language: Chinese if it is the preferred one,
//! otherwise English. Logs are always in English.

use std::sync::LazyLock;

use objc2_foundation::NSLocale;

static CHINESE: LazyLock<bool> = LazyLock::new(|| {
    NSLocale::preferredLanguages().firstObject().is_some_and(|language| is_chinese(&language.to_string()))
});

fn is_chinese(language: &str) -> bool {
    language.split('-').next() == Some("zh")
}

pub fn pick<T>(english: T, chinese: T) -> T {
    if *CHINESE {
        chinese
    } else {
        english
    }
}

/// Like `format!`, with the English text followed by the Chinese one.
macro_rules! tr {
    ($english:literal, $chinese:literal $(, $arg:expr)* $(,)?) => {
        $crate::i18n::pick(format_args!($english $(, $arg)*), format_args!($chinese $(, $arg)*)).to_string()
    };
}
pub(crate) use tr;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages() {
        assert!(["zh", "zh-Hans-CN", "zh-Hant-TW"].into_iter().all(is_chinese));
        assert!(!["en-CN", "ja-JP", "zha", ""].into_iter().any(is_chinese));
    }
}
