//! Go Unicode property identifier and alias lookup.
//!
//! Lists property identifiers and aliases from Go 1.26.5 `src/unicode/tables.go`. No Unicode range tables or case-fold
//! data are included: matching uses the Unicode tables shipped with the `regex` crate.

/// Maximum length of a canonicalized Go property identifier.
const MAX_CANONICAL_LEN: usize = 64;

/// Resolves a Go Unicode property name to its canonical `regex-syntax` property name.
///
/// Go accepts general categories, script names, and `Any`, matching case-insensitively while ignoring `_`, `-`, and
/// ASCII space separators. Returns `None` if `raw_name` contains disallowed characters or is not a Go property
/// identifier.
pub(crate) fn lookup(raw_name: &str) -> Option<&'static str> {
    if raw_name.is_empty() {
        return None;
    }

    let mut buf = [0u8; MAX_CANONICAL_LEN];
    let mut len = 0;

    for byte in raw_name.bytes() {
        match byte {
            b'_' | b'-' | b' ' => continue,
            b'A'..=b'Z' | b'a'..=b'z' => {
                if len == buf.len() {
                    return None;
                }
                buf[len] = byte.to_ascii_lowercase();
                len += 1;
            }
            _ => return None,
        }
    }

    if len == 0 {
        return None;
    }

    let key = &buf[..len];
    GO_PROPERTIES
        .binary_search_by_key(&key, |&(name, _)| name.as_bytes())
        .ok()
        .map(|idx| GO_PROPERTIES[idx].1)
}

/// Sorted mapping from canonicalized Go property identifiers to canonical `regex-syntax` names.
pub(crate) const GO_PROPERTIES: &[(&str, &str)] = &[
    ("adlam", "Adlam"),
    ("ahom", "Ahom"),
    ("anatolianhieroglyphs", "Anatolian_Hieroglyphs"),
    ("any", "Any"),
    ("arabic", "Arabic"),
    ("armenian", "Armenian"),
    ("ascii", "ASCII"),
    ("assigned", "Assigned"),
    ("avestan", "Avestan"),
    ("balinese", "Balinese"),
    ("bamum", "Bamum"),
    ("bassavah", "Bassa_Vah"),
    ("batak", "Batak"),
    ("bengali", "Bengali"),
    ("bhaiksuki", "Bhaiksuki"),
    ("bopomofo", "Bopomofo"),
    ("brahmi", "Brahmi"),
    ("braille", "Braille"),
    ("buginese", "Buginese"),
    ("buhid", "Buhid"),
    ("c", "C"),
    ("canadianaboriginal", "Canadian_Aboriginal"),
    ("carian", "Carian"),
    ("casedletter", "LC"),
    ("caucasianalbanian", "Caucasian_Albanian"),
    ("cc", "Cc"),
    ("cf", "Cf"),
    ("chakma", "Chakma"),
    ("cham", "Cham"),
    ("cherokee", "Cherokee"),
    ("chorasmian", "Chorasmian"),
    ("closepunctuation", "Pe"),
    ("cn", "Cn"),
    ("cntrl", "Cc"),
    ("co", "Co"),
    ("combiningmark", "M"),
    ("common", "Common"),
    ("connectorpunctuation", "Pc"),
    ("control", "Cc"),
    ("coptic", "Coptic"),
    ("cs", "Cs"),
    ("cuneiform", "Cuneiform"),
    ("currencysymbol", "Sc"),
    ("cypriot", "Cypriot"),
    ("cyprominoan", "Cypro_Minoan"),
    ("cyrillic", "Cyrillic"),
    ("dashpunctuation", "Pd"),
    ("decimalnumber", "Nd"),
    ("deseret", "Deseret"),
    ("devanagari", "Devanagari"),
    ("digit", "Nd"),
    ("divesakuru", "Dives_Akuru"),
    ("dogra", "Dogra"),
    ("duployan", "Duployan"),
    ("egyptianhieroglyphs", "Egyptian_Hieroglyphs"),
    ("elbasan", "Elbasan"),
    ("elymaic", "Elymaic"),
    ("enclosingmark", "Me"),
    ("ethiopic", "Ethiopic"),
    ("finalpunctuation", "Pf"),
    ("format", "Cf"),
    ("garay", "Garay"),
    ("georgian", "Georgian"),
    ("glagolitic", "Glagolitic"),
    ("gothic", "Gothic"),
    ("grantha", "Grantha"),
    ("greek", "Greek"),
    ("gujarati", "Gujarati"),
    ("gunjalagondi", "Gunjala_Gondi"),
    ("gurmukhi", "Gurmukhi"),
    ("gurungkhema", "Gurung_Khema"),
    ("han", "Han"),
    ("hangul", "Hangul"),
    ("hanifirohingya", "Hanifi_Rohingya"),
    ("hanunoo", "Hanunoo"),
    ("hatran", "Hatran"),
    ("hebrew", "Hebrew"),
    ("hiragana", "Hiragana"),
    ("imperialaramaic", "Imperial_Aramaic"),
    ("inherited", "Inherited"),
    ("initialpunctuation", "Pi"),
    ("inscriptionalpahlavi", "Inscriptional_Pahlavi"),
    ("inscriptionalparthian", "Inscriptional_Parthian"),
    ("javanese", "Javanese"),
    ("kaithi", "Kaithi"),
    ("kannada", "Kannada"),
    ("katakana", "Katakana"),
    ("kawi", "Kawi"),
    ("kayahli", "Kayah_Li"),
    ("kharoshthi", "Kharoshthi"),
    ("khitansmallscript", "Khitan_Small_Script"),
    ("khmer", "Khmer"),
    ("khojki", "Khojki"),
    ("khudawadi", "Khudawadi"),
    ("kiratrai", "Kirat_Rai"),
    ("l", "L"),
    ("lao", "Lao"),
    ("latin", "Latin"),
    ("lc", "LC"),
    ("lepcha", "Lepcha"),
    ("letter", "L"),
    ("letternumber", "Nl"),
    ("limbu", "Limbu"),
    ("lineara", "Linear_A"),
    ("linearb", "Linear_B"),
    ("lineseparator", "Zl"),
    ("lisu", "Lisu"),
    ("ll", "Ll"),
    ("lm", "Lm"),
    ("lo", "Lo"),
    ("lowercaseletter", "Ll"),
    ("lt", "Lt"),
    ("lu", "Lu"),
    ("lycian", "Lycian"),
    ("lydian", "Lydian"),
    ("m", "M"),
    ("mahajani", "Mahajani"),
    ("makasar", "Makasar"),
    ("malayalam", "Malayalam"),
    ("mandaic", "Mandaic"),
    ("manichaean", "Manichaean"),
    ("marchen", "Marchen"),
    ("mark", "M"),
    ("masaramgondi", "Masaram_Gondi"),
    ("mathsymbol", "Sm"),
    ("mc", "Mc"),
    ("me", "Me"),
    ("medefaidrin", "Medefaidrin"),
    ("meeteimayek", "Meetei_Mayek"),
    ("mendekikakui", "Mende_Kikakui"),
    ("meroiticcursive", "Meroitic_Cursive"),
    ("meroitichieroglyphs", "Meroitic_Hieroglyphs"),
    ("miao", "Miao"),
    ("mn", "Mn"),
    ("modi", "Modi"),
    ("modifierletter", "Lm"),
    ("modifiersymbol", "Sk"),
    ("mongolian", "Mongolian"),
    ("mro", "Mro"),
    ("multani", "Multani"),
    ("myanmar", "Myanmar"),
    ("n", "N"),
    ("nabataean", "Nabataean"),
    ("nagmundari", "Nag_Mundari"),
    ("nandinagari", "Nandinagari"),
    ("nd", "Nd"),
    ("newa", "Newa"),
    ("newtailue", "New_Tai_Lue"),
    ("nko", "Nko"),
    ("nl", "Nl"),
    ("no", "No"),
    ("nonspacingmark", "Mn"),
    ("number", "N"),
    ("nushu", "Nushu"),
    ("nyiakengpuachuehmong", "Nyiakeng_Puachue_Hmong"),
    ("ogham", "Ogham"),
    ("olchiki", "Ol_Chiki"),
    ("oldhungarian", "Old_Hungarian"),
    ("olditalic", "Old_Italic"),
    ("oldnortharabian", "Old_North_Arabian"),
    ("oldpermic", "Old_Permic"),
    ("oldpersian", "Old_Persian"),
    ("oldsogdian", "Old_Sogdian"),
    ("oldsoutharabian", "Old_South_Arabian"),
    ("oldturkic", "Old_Turkic"),
    ("olduyghur", "Old_Uyghur"),
    ("olonal", "Ol_Onal"),
    ("openpunctuation", "Ps"),
    ("oriya", "Oriya"),
    ("osage", "Osage"),
    ("osmanya", "Osmanya"),
    ("other", "C"),
    ("otherletter", "Lo"),
    ("othernumber", "No"),
    ("otherpunctuation", "Po"),
    ("othersymbol", "So"),
    ("p", "P"),
    ("pahawhhmong", "Pahawh_Hmong"),
    ("palmyrene", "Palmyrene"),
    ("paragraphseparator", "Zp"),
    ("paucinhau", "Pau_Cin_Hau"),
    ("pc", "Pc"),
    ("pd", "Pd"),
    ("pe", "Pe"),
    ("pf", "Pf"),
    ("phagspa", "Phags_Pa"),
    ("phoenician", "Phoenician"),
    ("pi", "Pi"),
    ("po", "Po"),
    ("privateuse", "Co"),
    ("ps", "Ps"),
    ("psalterpahlavi", "Psalter_Pahlavi"),
    ("punct", "P"),
    ("punctuation", "P"),
    ("rejang", "Rejang"),
    ("runic", "Runic"),
    ("s", "S"),
    ("samaritan", "Samaritan"),
    ("saurashtra", "Saurashtra"),
    ("sc", "Sc"),
    ("separator", "Z"),
    ("sharada", "Sharada"),
    ("shavian", "Shavian"),
    ("siddham", "Siddham"),
    ("signwriting", "SignWriting"),
    ("sinhala", "Sinhala"),
    ("sk", "Sk"),
    ("sm", "Sm"),
    ("so", "So"),
    ("sogdian", "Sogdian"),
    ("sorasompeng", "Sora_Sompeng"),
    ("soyombo", "Soyombo"),
    ("spaceseparator", "Zs"),
    ("spacingmark", "Mc"),
    ("sundanese", "Sundanese"),
    ("sunuwar", "Sunuwar"),
    ("surrogate", "Cs"),
    ("sylotinagri", "Syloti_Nagri"),
    ("symbol", "S"),
    ("syriac", "Syriac"),
    ("tagalog", "Tagalog"),
    ("tagbanwa", "Tagbanwa"),
    ("taile", "Tai_Le"),
    ("taitham", "Tai_Tham"),
    ("taiviet", "Tai_Viet"),
    ("takri", "Takri"),
    ("tamil", "Tamil"),
    ("tangsa", "Tangsa"),
    ("tangut", "Tangut"),
    ("telugu", "Telugu"),
    ("thaana", "Thaana"),
    ("thai", "Thai"),
    ("tibetan", "Tibetan"),
    ("tifinagh", "Tifinagh"),
    ("tirhuta", "Tirhuta"),
    ("titlecaseletter", "Lt"),
    ("todhri", "Todhri"),
    ("toto", "Toto"),
    ("tulutigalari", "Tulu_Tigalari"),
    ("ugaritic", "Ugaritic"),
    ("unassigned", "Cn"),
    ("uppercaseletter", "Lu"),
    ("vai", "Vai"),
    ("vithkuqi", "Vithkuqi"),
    ("wancho", "Wancho"),
    ("warangciti", "Warang_Citi"),
    ("yezidi", "Yezidi"),
    ("yi", "Yi"),
    ("z", "Z"),
    ("zanabazarsquare", "Zanabazar_Square"),
    ("zl", "Zl"),
    ("zp", "Zp"),
    ("zs", "Zs"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_strictly_sorted_and_fits_stack_buffer() {
        assert!(!GO_PROPERTIES.is_empty());
        for &(key, _) in GO_PROPERTIES {
            assert!(!key.is_empty());
            assert!(key.len() <= MAX_CANONICAL_LEN, "key too long: {key}");
            assert!(key.bytes().all(|b| b.is_ascii_lowercase()), "non-canonical key: {key}");
        }
        for pair in GO_PROPERTIES.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "GO_PROPERTIES is not strictly sorted: {:?} >= {:?}",
                pair[0].0,
                pair[1].0
            );
        }
    }

    #[test]
    fn lookup_canonicalizes_and_rejects_invalid_names() {
        assert_eq!(lookup("Greek"), Some("Greek"));
        assert_eq!(lookup("greek"), Some("Greek"));
        assert_eq!(lookup("Old_Italic"), Some("Old_Italic"));
        assert_eq!(lookup("old-italic"), Some("Old_Italic"));
        assert_eq!(lookup("Old Italic"), Some("Old_Italic"));
        assert_eq!(lookup("L"), Some("L"));
        assert_eq!(lookup("Any"), Some("Any"));
        assert_eq!(lookup("White_Space"), None);
        assert_eq!(lookup(""), None);
        assert_eq!(lookup("___"), None);
        assert_eq!(lookup("Greek1"), None);
        assert_eq!(lookup("sc=Greek"), None);
        assert_eq!(lookup(&"a".repeat(128)), None);
    }

    #[test]
    fn every_property_entry_compiles_positive_and_negated() {
        for &(key, _) in GO_PROPERTIES {
            let pos = format!(r"\p{{{key}}}");
            let neg = format!(r"\P{{{key}}}");
            crate::Regex::new(&pos).unwrap_or_else(|err| panic!("failed to compile {pos}: {err}"));
            crate::Regex::new(&neg).unwrap_or_else(|err| panic!("failed to compile {neg}: {err}"));
        }
    }
}
