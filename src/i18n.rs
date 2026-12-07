use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

pub const LANGUAGES: &[(&str, &str)] = &[
    ("en-US", "English (US)"),
    ("en-GB", "English (UK)"),
    ("fr", "Français (France)"),
    ("fr-CA", "Français (Canada)"),
    ("de", "Deutsch"),
    ("it", "Italiano"),
    ("es", "Español (España)"),
    ("es-419", "Español (Latinoamérica)"),
    ("pt-BR", "Português (Brasil)"),
    ("nl", "Nederlands"),
    ("pl", "Polski"),
    ("ru", "Русский"),
    ("ja", "日本語"),
    ("ko", "한국어"),
    ("zh-Hans", "简体中文"),
    ("zh-Hant", "繁體中文"),
];

pub fn pick(name: &str) -> Option<&'static str> {
    let normal = name.split(['.', '@']).next()?.replace('_', "-");
    if let Some(&(code, _)) = LANGUAGES
        .iter()
        .find(|(code, _)| code.eq_ignore_ascii_case(&normal))
    {
        return Some(code);
    }
    let mut parts = normal.split('-');
    let lang = parts.next()?.to_lowercase();
    let regions: Vec<_> = parts.map(str::to_uppercase).collect();
    match lang.as_str() {
        "en" => Some(if regions.is_empty() || regions.iter().any(|p| p == "US") {
            "en-US"
        } else {
            "en-GB"
        }),
        "es" => Some(if regions.is_empty() || regions.iter().any(|p| p == "ES") {
            "es"
        } else {
            "es-419"
        }),
        "fr" => Some(if regions.iter().any(|p| p == "CA") {
            "fr-CA"
        } else {
            "fr"
        }),
        "pt" => Some("pt-BR"),
        "zh" => Some(
            if regions
                .iter()
                .any(|p| matches!(p.as_str(), "TW" | "HK" | "MO" | "HANT"))
            {
                "zh-Hant"
            } else {
                "zh-Hans"
            },
        ),
        _ => LANGUAGES.iter().find(|(c, _)| *c == lang).map(|&(c, _)| c),
    }
}

pub fn system() -> &'static str {
    for key in ["LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(key)
            && let Some(code) = value.split(':').find_map(pick)
        {
            return code;
        }
    }
    pick(&sys_locale::get_locale().unwrap_or_default()).unwrap_or("en-US")
}

fn catalog(code: &str) -> Option<&'static str> {
    macro_rules! catalogs {
        ($($name:literal),*) => {match code { $($name => Some(include_str!(concat!("../assets/lang/", $name,".json"))),)* _=> None }}
    }
    catalogs!(
        "en-GB", "fr", "fr-CA", "de", "it", "es", "es-419", "pt-BR", "nl", "pl", "ru", "ja", "ko",
        "zh-Hans", "zh-Hant"
    )
}

type Catalogs = HashMap<String, HashMap<String, serde_json::Value>>;
static LOADED: LazyLock<Mutex<Catalogs>> = LazyLock::new(Default::default);

/// The launcher's language: the one chosen in Settings, else the system's.
pub fn language(settings: &serde_json::Value) -> &'static str {
    settings["uiLanguage"]
        .as_str()
        .and_then(pick)
        .unwrap_or_else(system)
}

/// The language the launcher shows, as `bind` or Preferences last set it (for [`now`]).
static CURRENT: Mutex<&'static str> = Mutex::new("en-US");

/// Sets the language [`now`] translates into.
pub fn set_current(language: &'static str) {
    *CURRENT.lock().unwrap_or_else(|error| error.into_inner()) = language;
}

/// `text` in the language the launcher shows now: for a line Rust sets on a property Slint draws as it is (a status,
/// a note). Each is a literal in a `now(...)` call, where scripts/translations.py finds it.
pub fn now(text: &str) -> String {
    let language = *CURRENT.lock().unwrap_or_else(|error| error.into_inner());
    lookup(language, text)
}

pub(crate) fn bind(locale: &crate::Locale<'_>, settings: &serde_json::Value) -> &'static str {
    let language = language(settings);
    set_current(language);
    crate::fonts::set_cjk_fallbacks(language);
    locale.set_language(language.into());
    bind_messages(locale);
    language
}

/// Mark model strings translated later by Slint for catalog extraction.
pub const fn key(text: &'static str) -> &'static str {
    text
}

pub fn bind_messages(locale: &crate::Locale<'_>) {
    locale.on_lookup(|language, key| lookup(&language, &key).into());
    locale.on_first_line(|text| text.trim().lines().next().unwrap_or_default().into());
    locale.on_after_first_line(|text| {
        let text = text.trim();
        text.split_once('\n')
            .map_or("", |(_, rest)| rest.trim())
            .into()
    });
    locale.on_fill(|pattern, first, second| {
        let mut rendered = String::new();
        let mut rest = pattern.as_str();
        while let Some(i) = rest.find('{') {
            rendered.push_str(&rest[..i]);
            rest = &rest[i + 1..];
            if let Some(tail) = rest.strip_prefix("0}") {
                rendered.push_str(&first);
                rest = tail;
            } else if let Some(tail) = rest.strip_prefix("1}") {
                rendered.push_str(&second);
                rest = tail;
            } else {
                rendered.push('{');
            }
        }
        rendered.push_str(rest);
        rendered.into()
    });
}

pub fn lookup(code: &str, key: &str) -> String {
    let mut loaded = LOADED.lock().unwrap_or_else(|error| error.into_inner());
    let parent = match code {
        "es-419" => "es",
        "fr-CA" => "fr",
        _ => "en-US",
    };
    for language in [code, parent] {
        let Some(source) = catalog(language) else {
            continue;
        };
        let texts = loaded.entry(language.to_owned()).or_insert_with(|| {
            serde_json::from_str(source).expect("valid bundled translation catalog")
        });
        if let Some(text) = texts.get(key).and_then(|v| v.as_str()) {
            return text.to_owned();
        }
    }
    key.to_owned()
}

/// The CLDR plural category of `n` in a language, as the catalogs' plural forms are keyed.
pub fn plural_category(code: &str, n: u64) -> &'static str {
    let (m10, m100) = (n % 10, n % 100);
    match code.split('-').next().unwrap_or("") {
        "ja" | "ko" | "zh" => "other",
        "fr" | "pt" if n <= 1 => "one",
        "fr" | "pt" | "es" | "it" if n != 0 && n.is_multiple_of(1_000_000) => "many",
        "es" | "it" if n == 1 => "one",
        "ru" if m10 == 1 && m100 != 11 => "one",
        "pl" if n == 1 => "one",
        "ru" | "pl" if (2..=4).contains(&m10) && !(12..=14).contains(&m100) => "few",
        "ru" | "pl" => "many",
        "fr" | "pt" | "es" | "it" => "other",
        _ if n == 1 => "one",
        _ => "other",
    }
}

/// A counted text: the catalog's plural form for `n` (keyed by the English `other` form), else the English `one` or
/// `other`. `{0}` is the count.
pub fn plural(code: &str, n: u64, one: &str, other: &str) -> String {
    let category = plural_category(code, n);
    let mut loaded = LOADED.lock().unwrap_or_else(|error| error.into_inner());
    let parent = match code {
        "es-419" => "es",
        "fr-CA" => "fr",
        _ => "en-US",
    };
    for language in [code, parent] {
        let Some(source) = catalog(language) else {
            continue;
        };
        let texts = loaded.entry(language.to_owned()).or_insert_with(|| {
            serde_json::from_str(source).expect("valid bundled translation catalog")
        });
        if let Some(forms) = texts.get(other).and_then(|v| v.as_object())
            && let Some(text) = forms
                .get(category)
                .or_else(|| forms.get("other"))
                .and_then(|v| v.as_str())
        {
            return text.replace("{0}", &n.to_string());
        }
    }
    if n == 1 { one } else { other }.replace("{0}", &n.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn translates_using_the_existing_catalog() {
        assert_eq!(pick("es_MX.UTF-8"), Some("es-419"));
        assert_eq!(pick("zh_HK"), Some("zh-Hant"));
        assert_eq!(lookup("fr", "Settings"), "Paramètres");
        assert_eq!(lookup("fr", "A missing phrase"), "A missing phrase");
    }
}
