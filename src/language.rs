//! The installer's translations: hydra-locales' `installer/` folder, the
//! `assets/locales` submodule. build.rs embeds every file there, so a language
//! added to hydra-locales needs no change here.
use crate::{model::Kind, platform};
use windows::{
    core::PCWSTR,
    Win32::Globalization::{
        GetLocaleInfoEx, GetUserDefaultLocaleName, ResolveLocaleName, LOCALE_IREADINGLAYOUT,
    },
};

/// One embedded translation file.
pub struct Language {
    /// Its hydra-locales code, such as `fr` or `pt-BR`.
    pub code: &'static str,
    json: &'static str,
}
include!(concat!(env!("OUT_DIR"), "/languages.rs"));

/// The chosen language, ready to draw with.
pub struct Locale {
    pub strings: serde_json::Value,
    /// The Windows locale name, NUL-terminated: DirectWrite picks fallback
    /// fonts by it (Segoe UI has no Chinese, Japanese or Korean).
    pub name: Vec<u16>,
    /// Written right to left, as Arabic and Persian are.
    pub rtl: bool,
}
impl Locale {
    pub fn new(language: &Language) -> Result<Self, String> {
        let code = platform::wide(language.code);
        // `zh` becomes `zh-CN`, `fr` becomes `fr-FR`.
        let mut name = [0u16; 85];
        let len = unsafe { ResolveLocaleName(PCWSTR(code.as_ptr()), Some(&mut name)) };
        let name = match usize::try_from(len) {
            Ok(len) if len > 1 => name[..len].to_vec(),
            _ => code.clone(),
        };
        // "1" means right to left.
        let mut layout = [0u16; 2];
        let rtl = unsafe {
            GetLocaleInfoEx(
                PCWSTR(code.as_ptr()),
                LOCALE_IREADINGLAYOUT,
                Some(&mut layout),
            )
        } > 0
            && layout[0] == u16::from(b'1');
        Ok(Self {
            strings: serde_json::from_str(language.json).map_err(platform::err)?,
            name,
            rtl,
        })
    }
    pub fn name(&self) -> PCWSTR {
        PCWSTR(self.name.as_ptr())
    }
}

/// The translation for a language tag such as `pt-BR` or `fr-CA`: the same
/// code, else the first with the same language (`pt-AO` gets `pt-BR`), else
/// English.
pub fn find(tag: &str) -> &'static Language {
    let tag = tag.trim_end_matches('\0').replace('_', "-");
    let language = |code: &str| code.split('-').next().unwrap_or("").to_ascii_lowercase();
    LANGUAGES
        .iter()
        .find(|l| l.code.eq_ignore_ascii_case(&tag))
        .or_else(|| {
            LANGUAGES
                .iter()
                .find(|l| language(l.code) == language(&tag))
        })
        .unwrap_or(&LANGUAGES[0])
}

/// The Windows user language, or `--lang <code>`.
pub fn user(args: &[String]) -> &'static Language {
    let tag = args
        .iter()
        .position(|a| a == "--lang")
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or_else(|| {
            let mut name = [0u16; 85];
            let len = unsafe { GetUserDefaultLocaleName(&mut name) };
            let len = usize::try_from(len).unwrap_or(1).max(1) - 1;
            String::from_utf16_lossy(&name[..len])
        });
    find(&tag)
}

/// `namespace.key` in `strings`, or nothing.
pub fn tr<'a>(strings: &'a serde_json::Value, key: &str) -> &'a str {
    let (namespace, key) = key.split_once('.').unwrap_or(("", key));
    strings[namespace][key].as_str().unwrap_or("")
}

/// An error's `title` or `body`, from `errors.<kind>_<field>`.
pub fn tr_error<'a>(strings: &'a serde_json::Value, kind: Kind, field: &str) -> &'a str {
    tr(strings, &format!("errors.{}_{field}", kind.key()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_comes_first() {
        assert_eq!(LANGUAGES[0].code, "en");
        assert!(LANGUAGES.len() > 1);
    }

    #[test]
    fn finds_the_closest_language() {
        let code = |tag| find(tag).code;
        assert_eq!(code("en-US"), "en");
        assert_eq!(code("pt-BR"), "pt-BR");
        assert_eq!(code("pt_br"), "pt-BR");
        assert_eq!(code("fr-CA"), "fr");
        assert_eq!(code("es-419"), "es");
        assert_eq!(code("ru-RU\0\0"), "ru");
        assert_eq!(code("pt-PT"), "pt-PT");
        assert_eq!(code("pt-AO"), "pt-BR");
        assert_eq!(code("zh-TW"), "zh");
        assert_eq!(code("tlh-QS"), "en");
        assert_eq!(code(""), "en");
    }

    #[test]
    fn asks_windows_for_the_direction_and_locale_name() {
        let locale = |code| Locale::new(find(code)).unwrap();
        assert!(locale("ar").rtl);
        assert!(locale("fa").rtl);
        assert!(!locale("en").rtl);
        assert!(!locale("ja").rtl);
        let zh = locale("zh").name;
        assert_eq!(String::from_utf16_lossy(&zh[..zh.len() - 1]), "zh-CN");
    }

    #[test]
    fn every_language_reads_and_has_every_string() {
        for language in LANGUAGES {
            let locale = Locale::new(language).unwrap();
            assert_eq!(locale.name.last(), Some(&0), "{}", language.code);
            for kind in Kind::ALL {
                for field in ["title", "body"] {
                    assert!(
                        !tr_error(&locale.strings, kind, field).is_empty(),
                        "{} has no errors.{}_{field}",
                        language.code,
                        kind.key()
                    );
                }
            }
            for key in [
                "install.description",
                "install.install_hydra",
                "install.delete_previous_installation",
                "install.downloading_title",
                "install.installing_title",
                "install.progress",
                "install.done_title",
                "install.done_message",
                "install.open_hydra",
                "install.try_again",
                "install.install_anyway",
                "uninstall.confirm",
                "uninstall.done",
                "uninstall.in_use",
                "uninstall.failed",
            ] {
                assert!(
                    !tr(&locale.strings, key).is_empty(),
                    "{} has no {key}",
                    language.code
                );
            }
        }
    }
}
