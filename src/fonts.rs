use slint::fontique_012::{
    fontique::{Collection, FallbackKey, FamilyId, GenericFamily, Script},
    shared_collection,
};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CjkRegion {
    SimplifiedChinese,
    TraditionalChinese,
    Japanese,
    Korean,
}

impl CjkRegion {
    fn for_language(language: &str) -> Option<Self> {
        match language {
            "zh-Hans" => Some(Self::SimplifiedChinese),
            "zh-Hant" => Some(Self::TraditionalChinese),
            "ja" => Some(Self::Japanese),
            "ko" => Some(Self::Korean),
            _ => None,
        }
    }

    fn han_order(self) -> [Self; 4] {
        match self {
            Self::SimplifiedChinese => [
                Self::SimplifiedChinese,
                Self::TraditionalChinese,
                Self::Japanese,
                Self::Korean,
            ],
            Self::TraditionalChinese => [
                Self::TraditionalChinese,
                Self::SimplifiedChinese,
                Self::Japanese,
                Self::Korean,
            ],
            Self::Japanese => [
                Self::Japanese,
                Self::SimplifiedChinese,
                Self::TraditionalChinese,
                Self::Korean,
            ],
            Self::Korean => [
                Self::Korean,
                Self::SimplifiedChinese,
                Self::TraditionalChinese,
                Self::Japanese,
            ],
        }
    }
}

struct CjkFamilies {
    sc: &'static [&'static str],
    tc: &'static [&'static str],
    jp: &'static [&'static str],
    kr: &'static [&'static str],
}

impl CjkFamilies {
    fn names(&self, region: CjkRegion) -> &'static [&'static str] {
        match region {
            CjkRegion::SimplifiedChinese => self.sc,
            CjkRegion::TraditionalChinese => self.tc,
            CjkRegion::Japanese => self.jp,
            CjkRegion::Korean => self.kr,
        }
    }
}

#[cfg(any(windows, test))]
const WINDOWS_CJK: CjkFamilies = CjkFamilies {
    sc: &[
        "Microsoft YaHei UI",
        "Microsoft YaHei",
        "DengXian",
        "SimHei",
        "SimSun",
        "SimSun-ExtB",
    ],
    tc: &[
        "Microsoft JhengHei UI",
        "Microsoft JhengHei",
        "PMingLiU",
        "MingLiU",
        "MingLiU-ExtB",
    ],
    jp: &[
        "Yu Gothic UI",
        "Yu Gothic",
        "Meiryo UI",
        "Meiryo",
        "MS PGothic",
        "MS Gothic",
    ],
    kr: &["Malgun Gothic", "Gulim", "Dotum"],
};

#[cfg(target_os = "macos")]
const MACOS_CJK: CjkFamilies = CjkFamilies {
    sc: &["PingFang SC", "Hiragino Sans GB", "STHeiti"],
    tc: &["PingFang TC", "PingFang HK"],
    jp: &["Hiragino Sans", "Hiragino Kaku Gothic ProN"],
    kr: &["Apple SD Gothic Neo"],
};

#[cfg(not(any(windows, target_os = "macos")))]
const LINUX_CJK: CjkFamilies = CjkFamilies {
    sc: &[
        "Noto Sans CJK SC",
        "Source Han Sans SC",
        "Source Han Sans CN",
        "WenQuanYi Micro Hei",
        "WenQuanYi Zen Hei",
        "Droid Sans Fallback",
        "AR PL UMing CN",
    ],
    tc: &[
        "Noto Sans CJK TC",
        "Noto Sans CJK HK",
        "Source Han Sans TC",
        "Source Han Sans TW",
        "Source Han Sans HK",
        "AR PL UMing TW",
        "AR PL UMing HK",
    ],
    jp: &[
        "Noto Sans CJK JP",
        "Source Han Sans JP",
        "IPAexGothic",
        "IPAPGothic",
        "VL PGothic",
        "TakaoPGothic",
    ],
    kr: &[
        "Noto Sans CJK KR",
        "Source Han Sans KR",
        "UnDotum",
        "NanumGothic",
    ],
};

fn platform_cjk() -> &'static CjkFamilies {
    #[cfg(windows)]
    {
        &WINDOWS_CJK
    }
    #[cfg(target_os = "macos")]
    {
        &MACOS_CJK
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        &LINUX_CJK
    }
}

pub fn register_inter_fallback() {
    let mut fonts = shared_collection();
    if let Some(inter) = fonts.family_id("Inter")
        && !fonts
            .generic_families(GenericFamily::SansSerif)
            .any(|id| id == inter)
    {
        fonts.append_generic_families(GenericFamily::SansSerif, std::iter::once(inter));
    }
}

static INITIAL_HAN_FALLBACKS: OnceLock<Vec<FamilyId>> = OnceLock::new();

/// Slint does not pass a text locale to Parley, so fontique queries the OS with a single shared
/// sample character (`今`) and an empty locale. On Windows DirectWrite returns Yu Gothic UI alone,
/// which lacks many Simplified and Traditional Chinese glyphs and leaves them as tofu boxes.
/// Setting an ordered chain per CJK script puts the active language's native face first (or keeps
/// the system's existing Han preference first for non-CJK environments) while keeping the other
/// CJK scripts reachable (for the language picker, profiles, saves, and mods).
pub fn set_cjk_fallbacks(language: &str) {
    let mut fonts = shared_collection();
    let initial_han = INITIAL_HAN_FALLBACKS.get_or_init(|| {
        fonts
            .fallback_families(FallbackKey::new(Script::from_bytes(*b"Hani"), None))
            .collect()
    });
    configure_cjk_fallbacks(
        &mut fonts,
        language,
        crate::i18n::system(),
        initial_han,
        platform_cjk(),
    );
}

fn apply_script_fallbacks(
    fonts: &mut Collection,
    script: Script,
    preferred: &[FamilyId],
    order: [CjkRegion; 4],
    catalog: &CjkFamilies,
) {
    let key = FallbackKey::new(script, None);
    let existing: Vec<FamilyId> = fonts.fallback_families(key).collect();
    let mut desired: Vec<FamilyId> = Vec::new();
    for id in preferred {
        if !desired.contains(id) {
            desired.push(*id);
        }
    }
    for region in order {
        for name in catalog.names(region) {
            if let Some(id) = fonts.family_id(name)
                && !desired.contains(&id)
            {
                desired.push(id);
            }
        }
    }
    for id in &existing {
        if !desired.contains(id) {
            desired.push(*id);
        }
    }
    if !desired.is_empty() && desired != existing {
        fonts.set_fallbacks(key, desired.into_iter());
    }
}

fn configure_cjk_fallbacks(
    fonts: &mut Collection,
    language: &str,
    system_language: &str,
    initial_han: &[FamilyId],
    catalog: &CjkFamilies,
) {
    let han_region =
        CjkRegion::for_language(language).or_else(|| CjkRegion::for_language(system_language));
    let (han_preferred, han_order) = match han_region {
        Some(region) => (&[][..], region.han_order()),
        None => (initial_han, CjkRegion::SimplifiedChinese.han_order()),
    };

    apply_script_fallbacks(
        fonts,
        Script::from_bytes(*b"Hani"),
        han_preferred,
        han_order,
        catalog,
    );
    apply_script_fallbacks(
        fonts,
        Script::from_bytes(*b"Hira"),
        &[],
        CjkRegion::Japanese.han_order(),
        catalog,
    );
    apply_script_fallbacks(
        fonts,
        Script::from_bytes(*b"Kana"),
        &[],
        CjkRegion::Japanese.han_order(),
        catalog,
    );
    apply_script_fallbacks(
        fonts,
        Script::from_bytes(*b"Hang"),
        &[],
        CjkRegion::Korean.han_order(),
        catalog,
    );
    apply_script_fallbacks(
        fonts,
        Script::from_bytes(*b"Bopo"),
        &[],
        CjkRegion::TraditionalChinese.han_order(),
        catalog,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::fontique_012::fontique::{
        Blob, CollectionOptions, FontInfoOverride, QueryFamily, QueryStatus, SourceCache,
    };
    use std::sync::Arc;

    fn register_named(fonts: &mut Collection, data: &'static [u8], name: &str) -> FamilyId {
        let registered = fonts.register_fonts(
            Blob::new(Arc::new(data)),
            Some(FontInfoOverride {
                family_name: Some(name),
                ..Default::default()
            }),
        );
        registered[0].0
    }

    fn resolve_char_family(
        fonts: &mut Collection,
        source_cache: &mut SourceCache,
        primary: &str,
        script: Script,
        ch: char,
    ) -> Option<FamilyId> {
        let mut query = fonts.query(source_cache);
        query.set_families([QueryFamily::Named(primary)]);
        query.set_fallbacks(FallbackKey::new(script, None));
        let mut matched = None;
        query.matches_with(|font| {
            if font
                .charmap()
                .and_then(|map| map.map(ch))
                .is_some_and(|gid| gid != 0)
            {
                matched = Some(font.family.0);
                QueryStatus::Stop
            } else {
                QueryStatus::Continue
            }
        });
        matched
    }

    #[test]
    fn windows_zh_hans_prefers_yahei_and_resolves_glyphs_missing_from_yu_gothic() {
        let mut fonts = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        let mut cache = SourceCache::default();

        register_named(
            &mut fonts,
            include_bytes!("../assets/fonts/AtkinsonHyperlegibleNext-Regular.ttf"),
            "Atkinson Hyperlegible Next",
        );
        let yu_gothic = register_named(
            &mut fonts,
            include_bytes!("../assets/fonts/LongshotDisplayJP-Black.ttf"),
            "Yu Gothic UI",
        );
        let yahei = register_named(
            &mut fonts,
            include_bytes!("../assets/fonts/LongshotDisplayHans-Black.ttf"),
            "Microsoft YaHei UI",
        );
        let jhenghei = register_named(
            &mut fonts,
            include_bytes!("../assets/fonts/LongshotDisplayHant-Black.ttf"),
            "Microsoft JhengHei UI",
        );
        let malgun = register_named(
            &mut fonts,
            include_bytes!("../assets/fonts/LongshotDisplayKR-Black.ttf"),
            "Malgun Gothic",
        );

        let hani = Script::from_bytes(*b"Hani");
        // Reproduce DirectWrite's default single-font Hani fallback to Yu Gothic UI.
        fonts.set_fallbacks(FallbackKey::new(hani, None), std::iter::once(yu_gothic));
        for missing_in_jp in ['页', '组', '设', '动', '团', '队', '检', '查'] {
            assert_eq!(
                resolve_char_family(
                    &mut fonts,
                    &mut cache,
                    "Atkinson Hyperlegible Next",
                    hani,
                    missing_in_jp
                ),
                None,
                "Yu Gothic UI alone should not cover {missing_in_jp}"
            );
        }

        let initial_han = [yu_gothic];
        configure_cjk_fallbacks(&mut fonts, "zh-Hans", "en-US", &initial_han, &WINDOWS_CJK);
        let chain: Vec<_> = fonts
            .fallback_families(FallbackKey::new(hani, None))
            .collect();
        assert_eq!(chain, vec![yahei, jhenghei, yu_gothic, malgun]);
        for ch in [
            '主', '页', '存', '档', '版', '本', '模', '组', '设', '置', '启', '动', '来', '自',
            '团', '队', '正', '在', '检', '查', '立', '即',
        ] {
            assert_eq!(
                resolve_char_family(
                    &mut fonts,
                    &mut cache,
                    "Atkinson Hyperlegible Next",
                    hani,
                    ch
                ),
                Some(yahei),
                "zh-Hans should resolve {ch} with Microsoft YaHei UI"
            );
        }

        // Switching to Japanese puts Yu Gothic UI first while keeping Chinese glyphs reachable.
        configure_cjk_fallbacks(&mut fonts, "ja", "en-US", &initial_han, &WINDOWS_CJK);
        let chain: Vec<_> = fonts
            .fallback_families(FallbackKey::new(hani, None))
            .collect();
        assert_eq!(chain, vec![yu_gothic, yahei, jhenghei, malgun]);
        assert_eq!(
            resolve_char_family(
                &mut fonts,
                &mut cache,
                "Atkinson Hyperlegible Next",
                hani,
                '設'
            ),
            Some(yu_gothic)
        );
        assert_eq!(
            resolve_char_family(
                &mut fonts,
                &mut cache,
                "Atkinson Hyperlegible Next",
                hani,
                '设'
            ),
            Some(yahei)
        );

        // Switching to Traditional Chinese puts Microsoft JhengHei UI first.
        configure_cjk_fallbacks(&mut fonts, "zh-Hant", "en-US", &initial_han, &WINDOWS_CJK);
        let chain: Vec<_> = fonts
            .fallback_families(FallbackKey::new(hani, None))
            .collect();
        assert_eq!(chain, vec![jhenghei, yahei, yu_gothic, malgun]);
        assert_eq!(
            resolve_char_family(
                &mut fonts,
                &mut cache,
                "Atkinson Hyperlegible Next",
                hani,
                '設'
            ),
            Some(jhenghei)
        );

        // Korean maps Hangul to Malgun Gothic and orders Hanja with Malgun Gothic first.
        configure_cjk_fallbacks(&mut fonts, "ko", "en-US", &initial_han, &WINDOWS_CJK);
        let hang = Script::from_bytes(*b"Hang");
        assert_eq!(
            resolve_char_family(
                &mut fonts,
                &mut cache,
                "Atkinson Hyperlegible Next",
                hang,
                '한'
            ),
            Some(malgun)
        );
        let chain: Vec<_> = fonts
            .fallback_families(FallbackKey::new(hani, None))
            .collect();
        assert_eq!(chain, vec![malgun, yahei, jhenghei, yu_gothic]);
    }

    #[test]
    fn non_cjk_ui_preserves_system_han_preference_and_appends_missing_cjk_fallbacks() {
        let mut fonts = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        let mut cache = SourceCache::default();
        register_named(
            &mut fonts,
            include_bytes!("../assets/fonts/AtkinsonHyperlegibleNext-Regular.ttf"),
            "Atkinson Hyperlegible Next",
        );
        let custom = register_named(
            &mut fonts,
            include_bytes!("../assets/fonts/LongshotDisplayHans-Black.ttf"),
            "Custom CJK",
        );
        let hani = Script::from_bytes(*b"Hani");
        fonts.set_fallbacks(FallbackKey::new(hani, None), std::iter::once(custom));

        // With no known platform fonts installed, the existing fallback is preserved.
        configure_cjk_fallbacks(&mut fonts, "zh-Hans", "en-US", &[custom], &WINDOWS_CJK);
        assert_eq!(
            fonts
                .fallback_families(FallbackKey::new(hani, None))
                .collect::<Vec<_>>(),
            vec![custom]
        );

        let yu_gothic = register_named(
            &mut fonts,
            include_bytes!("../assets/fonts/LongshotDisplayJP-Black.ttf"),
            "Yu Gothic UI",
        );
        let yahei = register_named(
            &mut fonts,
            include_bytes!("../assets/fonts/LongshotDisplayHans-Black.ttf"),
            "Microsoft YaHei UI",
        );

        // Non-CJK launcher on a non-CJK OS preserves the system's existing Han preference first
        // while appending missing CJK families behind it so Chinese characters do not box.
        fonts.set_fallbacks(FallbackKey::new(hani, None), std::iter::once(yu_gothic));
        configure_cjk_fallbacks(&mut fonts, "en-US", "en-US", &[yu_gothic], &WINDOWS_CJK);
        assert_eq!(
            fonts
                .fallback_families(FallbackKey::new(hani, None))
                .collect::<Vec<_>>(),
            vec![yu_gothic, yahei]
        );
        assert_eq!(
            resolve_char_family(
                &mut fonts,
                &mut cache,
                "Atkinson Hyperlegible Next",
                hani,
                '新'
            ),
            Some(yu_gothic)
        );
        assert_eq!(
            resolve_char_family(
                &mut fonts,
                &mut cache,
                "Atkinson Hyperlegible Next",
                hani,
                '动'
            ),
            Some(yahei)
        );

        // Switching to zh-Hans puts YaHei first, and switching back to en-US restores the system's
        // initial Han preference first while keeping YaHei in the chain.
        configure_cjk_fallbacks(&mut fonts, "zh-Hans", "en-US", &[yu_gothic], &WINDOWS_CJK);
        assert_eq!(
            fonts
                .fallback_families(FallbackKey::new(hani, None))
                .collect::<Vec<_>>(),
            vec![yahei, yu_gothic]
        );
        configure_cjk_fallbacks(&mut fonts, "en-US", "en-US", &[yu_gothic], &WINDOWS_CJK);
        assert_eq!(
            fonts
                .fallback_families(FallbackKey::new(hani, None))
                .collect::<Vec<_>>(),
            vec![yu_gothic, yahei]
        );

        // Non-CJK launcher on a Japanese OS prefers Japanese first, keeping SC and custom fallback.
        fonts.set_fallbacks(FallbackKey::new(hani, None), std::iter::once(custom));
        configure_cjk_fallbacks(&mut fonts, "en-US", "ja", &[custom], &WINDOWS_CJK);
        assert_eq!(
            fonts
                .fallback_families(FallbackKey::new(hani, None))
                .collect::<Vec<_>>(),
            vec![yu_gothic, yahei, custom]
        );
    }

    #[test]
    fn shared_collection_clone_sees_updated_cjk_fallbacks_after_language_switch() {
        let mut slint_clone = Collection::new(CollectionOptions {
            shared: true,
            system_fonts: false,
        });
        let mut app_clone = slint_clone.clone();
        let mut cache = SourceCache::default();

        register_named(
            &mut slint_clone,
            include_bytes!("../assets/fonts/AtkinsonHyperlegibleNext-Regular.ttf"),
            "Atkinson Hyperlegible Next",
        );
        let yu_gothic = register_named(
            &mut slint_clone,
            include_bytes!("../assets/fonts/LongshotDisplayJP-Black.ttf"),
            "Yu Gothic UI",
        );
        let yahei = register_named(
            &mut slint_clone,
            include_bytes!("../assets/fonts/LongshotDisplayHans-Black.ttf"),
            "Microsoft YaHei UI",
        );

        let hani = Script::from_bytes(*b"Hani");

        // Start in Japanese: Slint's clone caches Yu Gothic UI first for Hani.
        configure_cjk_fallbacks(&mut app_clone, "ja", "en-US", &[yu_gothic], &WINDOWS_CJK);
        assert_eq!(
            resolve_char_family(
                &mut slint_clone,
                &mut cache,
                "Atkinson Hyperlegible Next",
                hani,
                '新'
            ),
            Some(yu_gothic)
        );
        // Characters missing from Yu Gothic UI still fall through to Microsoft YaHei UI.
        assert_eq!(
            resolve_char_family(
                &mut slint_clone,
                &mut cache,
                "Atkinson Hyperlegible Next",
                hani,
                '动'
            ),
            Some(yahei)
        );

        // Switch to Simplified Chinese via the app's clone; Slint's clone must see YaHei first.
        configure_cjk_fallbacks(
            &mut app_clone,
            "zh-Hans",
            "en-US",
            &[yu_gothic],
            &WINDOWS_CJK,
        );
        assert_eq!(
            resolve_char_family(
                &mut slint_clone,
                &mut cache,
                "Atkinson Hyperlegible Next",
                hani,
                '新'
            ),
            Some(yahei)
        );
        assert_eq!(
            resolve_char_family(
                &mut slint_clone,
                &mut cache,
                "Atkinson Hyperlegible Next",
                hani,
                '动'
            ),
            Some(yahei)
        );
    }
}
