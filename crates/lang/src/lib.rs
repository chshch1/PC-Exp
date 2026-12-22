//! The languages Arke has texts in, in one list ([`LANGS`]).
//!
//! What the app, the platform layer, the tests and `cargo xtask i18n` each used to repeat about a
//! language is a field of its entry here: what it is called in its own words, which system locales
//! stand for it, whether its menus underline a letter of the words or write the key after them,
//! its plural forms, and the layout of its text. A language is added with `cargo xtask i18n add`,
//! which writes the entry; a field is not optional, so the compiler asks for each one.
//!
//! Some things stay lists of their own, each checked by a test that names it (`cargo xtask i18n
//! check` and the tests of `tools/xtask/src/i18n.rs`): the changelogs' three languages
//! (`arke_notes::LANGS`), the Inno Setup languages (`installer/arke.iss`), the language links of
//! the READMEs, and the `.typos.toml` rule that skips the locale files' lines.

/// The locale of the texts Arke falls back to: the source of every translation.
pub const FALLBACK: &str = "en";

/// Where a language's menus put the access keys: the letter that picks a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessKeys {
    /// A letter of the row's own words, underlined (`Copy`, `Kopieren`, `Копировать`).
    InWord,
    /// Written after the text in brackets, `(C)`: the words have no letter to underline in the
    /// way the system's own menus do (Chinese, Japanese, Korean, Thai).
    AfterText,
}

/// How a language counts: the texts a counted message (`tn!`) has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plural {
    /// A text for exactly one (`..._one`) and one for any other number (`..._other`).
    OneOther,
    /// No plural forms: `..._one` and `..._other` carry the same text.
    Single,
}

/// The locale text of a language is laid out in, when it differs from the system's.
///
/// DirectWrite picks the font for the characters the UI font lacks by the locale, and the Han
/// characters Chinese, Japanese and Korean share take its shapes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextLocale {
    /// The locale tag (`ja-JP`).
    pub tag: &'static str,
    /// Whether a system locale that is the language alone (`ja`, not `ja-JP`) is already that
    /// language and script. A bare `zh` names no script, so Simplified Chinese says no.
    pub bare_counts: bool,
}

/// One language of Arke.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lang {
    /// The locale code of its texts in `locales/*.yml` (`pt-BR`).
    pub code: &'static str,
    /// What it is called in its own words, as the language list of Settings shows it.
    pub native: &'static str,
    /// The system locales (lower case, `de` or `zh-hk`) that stand for it: each matches itself
    /// and its regions (`de`, `de-AT`, `de_CH`). A language listed before another wins where
    /// both match (`zh-hk` before `zh`).
    pub system: &'static [&'static str],
    /// Words inside a system locale name that stand for it wherever they are (`hant`, as in
    /// `zh-Hant-CN`); these are tried before every [`Self::system`].
    pub system_scripts: &'static [&'static str],
    /// Where its menus put the access keys.
    pub keys: AccessKeys,
    /// Its plural forms.
    pub plural: Plural,
    /// The locale its text is laid out in, if it has one of its own.
    pub text_locale: Option<TextLocale>,
    /// Whether the repository has a README for it: the first language with `readme: true` has
    /// `README.md` (this build's is in Simplified Chinese), a further one `README.<code>.md`.
    pub readme: bool,
}

/// Every language, English included, in the order Settings lists them.
///
/// This build ships Simplified Chinese only: English stays as [`FALLBACK`], the source of every
/// translation. `cargo xtask i18n add <code> ...` writes a new entry above the marker line.
pub const LANGS: &[Lang] = &[
    Lang {
        code: "zh-CN",
        native: "简体中文",
        // Every other Chinese locale is read as Simplified: zh-SG, zh-Hans-*, a bare zh.
        system: &["zh"],
        system_scripts: &[],
        keys: AccessKeys::AfterText,
        plural: Plural::Single,
        text_locale: Some(TextLocale {
            tag: "zh-CN",
            bare_counts: false,
        }),
        readme: true,
    },
    Lang {
        code: "en",
        native: "English",
        system: &["en"],
        system_scripts: &[],
        keys: AccessKeys::InWord,
        plural: Plural::OneOther,
        text_locale: None,
        readme: false,
    },
    // xtask i18n add inserts a new language above this line.
];

impl Lang {
    /// Its name in `settings.json` and the Language setting: the code in lower case with `_`
    /// (`pt_br`).
    pub fn setting(&self) -> String {
        self.code.to_ascii_lowercase().replace('-', "_")
    }

    /// Whether its menus write the access key after the text.
    pub fn keys_after_text(&self) -> bool {
        self.keys == AccessKeys::AfterText
    }
}

/// The language whose locale code is `code`.
pub fn find(code: &str) -> Option<&'static Lang> {
    LANGS.iter().find(|lang| lang.code == code)
}

/// The language `settings.json` names `setting` (`pt_br`).
pub fn from_setting(setting: &str) -> Option<&'static Lang> {
    LANGS.iter().find(|lang| lang.setting() == setting)
}

/// Every locale code, in the order of [`LANGS`].
pub fn codes() -> impl Iterator<Item = &'static str> {
    LANGS.iter().map(|lang| lang.code)
}

/// Whether the lower-case locale name is `code` itself or one of its regions (`de`, `de-AT`).
pub fn is_language(lower: &str, code: &str) -> bool {
    lower
        .strip_prefix(code)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', '_']))
}

/// The language a system locale name (`zh-HK`, `de-AT`, `pt_PT`) stands for; `None` for one
/// Arke has no texts in (it would read as English).
pub fn for_system(system: &str) -> Option<&'static Lang> {
    // POSIX names (`zh_TW`) and Windows' (`zh-TW`) are the same locale.
    let lower = system.to_ascii_lowercase().replace('_', "-");
    // Traditional first: "zh-Hant-CN" style names would otherwise look Simplified.
    let by_script = LANGS.iter().find(|lang| {
        lang.system_scripts
            .iter()
            .any(|script| lower.contains(script))
    });
    by_script.or_else(|| {
        LANGS
            .iter()
            .find(|lang| lang.system.iter().any(|name| is_language(&lower, name)))
    })
}

/// The language whose locale `locale` names, as the code or as a system locale (`ja-JP`): what
/// `ARKE_LANG` and the locale the UI runs in may hold.
pub fn for_locale(locale: &str) -> Option<&'static Lang> {
    find(locale).or_else(|| for_system(locale))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn codes_and_names_are_unique_and_english_is_there() {
        let mut seen = BTreeSet::new();
        let mut settings = BTreeSet::new();
        let mut natives = BTreeSet::new();
        for lang in LANGS {
            assert!(
                !lang.code.is_empty()
                    && lang
                        .code
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-'),
                "{}",
                lang.code
            );
            assert!(seen.insert(lang.code), "{} twice", lang.code);
            assert!(settings.insert(lang.setting()), "{} twice", lang.code);
            assert!(!lang.native.trim().is_empty(), "{} has no name", lang.code);
            assert!(natives.insert(lang.native), "{} twice", lang.native);
            assert!(
                !lang.system.is_empty(),
                "{} stands for no system locale",
                lang.code
            );
        }
        assert!(find(FALLBACK).is_some(), "the fallback is in the list");
    }

    #[test]
    fn a_language_is_found_by_its_code_and_its_setting() {
        for lang in LANGS {
            assert_eq!(find(lang.code), Some(lang));
            assert_eq!(from_setting(&lang.setting()), Some(lang));
        }
        // The names settings.json has held since the languages were enum variants.
        let settings: Vec<String> = LANGS.iter().map(Lang::setting).collect();
        for old in ["zh_cn", "en"] {
            assert!(settings.iter().any(|s| s == old), "{old}");
        }
        assert_eq!(find("pt-br"), None, "codes are case sensitive");
        assert_eq!(from_setting("system"), None);
    }

    /// The names and entries in the lists are written the way the matching reads them.
    #[test]
    fn system_names_are_lower_case_and_each_language_stands_for_itself() {
        for lang in LANGS {
            for name in lang.system.iter().chain(lang.system_scripts) {
                assert_eq!(*name, name.to_ascii_lowercase(), "{}", lang.code);
            }
            assert_eq!(for_system(lang.code), Some(lang), "{}", lang.code);
            assert_eq!(
                for_system(&lang.code.replace('-', "_")),
                Some(lang),
                "{}",
                lang.code
            );
            if let Some(text) = lang.text_locale {
                assert!(!text.tag.is_empty(), "{}", lang.code);
            }
        }
    }

    #[test]
    fn system_locales_map_to_languages() {
        let code = |system: &str| for_system(system).map(|lang| lang.code);
        // Every Chinese locale is read as Simplified: this build has no Traditional texts.
        for cn in [
            "zh-CN",
            "zh-SG",
            "zh-Hans-HK",
            "zh-TW",
            "zh-HK",
            "zh-Hant-CN",
            "zh",
            "ZH-cn",
            "zh_CN",
        ] {
            assert_eq!(code(cn), Some("zh-CN"), "{cn}");
        }
        assert_eq!(code("EN-us"), Some("en"));
        for none in ["", "nl-NL", "zhx", "dex", "ja-JP", "kok-IN", "thx"] {
            assert_eq!(code(none), None, "{none:?}");
        }
        assert_eq!(for_locale("zh-CN").map(|l| l.code), Some("zh-CN"));
        assert_eq!(for_locale("en-GB").map(|l| l.code), Some("en"));
        assert_eq!(for_locale("xx"), None);
    }

    #[test]
    fn only_the_scripts_without_letters_to_underline_write_keys_after_the_text() {
        let after: Vec<&str> = LANGS
            .iter()
            .filter(|lang| lang.keys_after_text())
            .map(|lang| lang.code)
            .collect();
        assert_eq!(after, ["zh-CN"]);
    }
}
