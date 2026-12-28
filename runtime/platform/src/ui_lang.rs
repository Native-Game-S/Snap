//! PC 自有界面文案（设置页、改键、Mod 管理、按键提示 HUD）的中文 / 英文选择。
//!
//! 语言取自游戏自身的文本库：查询原版“音频 / 显示 / 控制”设置分页标题，中文文本库 → 中文，
//! 其他任何游戏语言 → 英文。不新增 hook，不改 `data.rpf`；文本库尚未就绪时保持未知，
//! 期间沿用中文。

use std::sync::atomic::{AtomicU8, Ordering};

/// 原版设置分页标题的 CText 哈希（见 `gta6_pc_settings_build_categories` 的 `title_h`）。
pub const NATIVE_PROBE_HASHES: [u32; 3] = [0x614b_2d9f, 0xc399_a717, 0x3516_8db3];

const LANG_UNKNOWN: u8 = 0;
const LANG_ZH: u8 = 1;
const LANG_EN: u8 = 2;

static LANG: AtomicU8 = AtomicU8::new(LANG_UNKNOWN);

#[cfg(test)]
thread_local! {
    static TEST_ENGLISH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 英文文案中不允许残留中文、全角标点，或会被 fwui 当成标签解析的尖括号。
#[cfg(test)]
pub fn assert_english_ui_text(s: &str) {
    let bad = |c: char| ('\u{3000}'..='\u{9FFF}').contains(&c) || ('\u{FF00}'..='\u{FFEF}').contains(&c);
    assert!(!s.is_empty() && !s.chars().any(|c| bad(c) || c == '<' || c == '>'), "{s}");
}

/// 仅影响当前测试线程，避免并行测试互相干扰。
#[cfg(test)]
pub fn set_test_english(on: bool) {
    TEST_ENGLISH.with(|c| c.set(on));
}

#[inline]
pub fn is_english() -> bool {
    #[cfg(test)]
    if TEST_ENGLISH.with(|c| c.get()) {
        return true;
    }
    LANG.load(Ordering::Acquire) == LANG_EN
}

#[inline]
pub fn is_known() -> bool {
    LANG.load(Ordering::Acquire) != LANG_UNKNOWN
}

/// 按当前语言选择静态文案。
#[inline]
pub fn tr(zh: &'static str, en: &'static str) -> &'static str {
    if is_english() { en } else { zh }
}

/// `format!` 的双语版本：两条格式串共用同一组参数。
#[macro_export]
macro_rules! trf {
    ($zh:literal, $en:literal $(, $arg:expr)* $(,)?) => {
        if $crate::ui_lang::is_english() {
            format!($en $(, $arg)*)
        } else {
            format!($zh $(, $arg)*)
        }
    };
}

/// 判断一条原版文案是否为中文；空文案或非 UTF-8 无法判断。
/// 日文、韩文同样可能含汉字，因此出现假名或谚文时不算中文。
pub fn native_text_is_chinese(text: &[u8]) -> Option<bool> {
    let s = std::str::from_utf8(text).ok()?;
    if s.trim().is_empty() {
        return None;
    }
    let has_han = s.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c));
    let has_kana_or_hangul = s
        .chars()
        .any(|c| ('\u{3040}'..='\u{30FF}').contains(&c) || ('\u{AC00}'..='\u{D7AF}').contains(&c));
    Some(has_han && !has_kana_or_hangul)
}

/// 用 `lookup`（原版 `CText::Get`）查询分页标题并更新当前语言。
pub fn refresh_from_native<'a>(mut lookup: impl FnMut(u32) -> Option<&'a [u8]>) {
    let Some(chinese) = NATIVE_PROBE_HASHES
        .iter()
        .find_map(|&h| lookup(h).and_then(native_text_is_chinese))
    else {
        return;
    };
    let new = if chinese { LANG_ZH } else { LANG_EN };
    if LANG.swap(new, Ordering::AcqRel) != new {
        crate::pc_keybind_hud::on_language_changed();
        crate::pc_log!(
            "[UI_LANG] pc_ui_text={} (from native settings titles)",
            if chinese { "zh" } else { "en" }
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_titles_select_chinese_only_for_chinese_text() {
        for (text, want) in [
            ("音频", Some(true)),
            ("音訊", Some(true)),
            ("Audio", Some(false)),
            ("オーディオ", Some(false)),
            ("音声の設定", Some(false)),
            ("오디오", Some(false)),
            ("Аудио", Some(false)),
            ("", None),
            (" ", None),
        ] {
            assert_eq!(native_text_is_chinese(text.as_bytes()), want, "{text}");
        }
        assert_eq!(native_text_is_chinese(&[0xff, 0xfe]), None);
    }

    #[test]
    fn tr_and_trf_follow_the_selected_language() {
        let n = 3;
        assert_eq!(tr("关闭", "Off"), "关闭");
        assert_eq!(trf!("共 {n} 项 {}", "{n} items {}", "x"), "共 3 项 x");
        set_test_english(true);
        assert_eq!(tr("关闭", "Off"), "Off");
        assert_eq!(trf!("共 {n} 项 {}", "{n} items {}", "x"), "3 items x");
        set_test_english(false);
    }
}
