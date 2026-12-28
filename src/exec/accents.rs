//! Letters without their accents, for the flag `a` of regular expressions.

use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::sync::OnceLock;

/// The rules for letters of the CLDR transform Latin-ASCII, release 49: each
/// letter and what it becomes.
const LATIN_ASCII: &str = r#"
ÆAE ÐD ØO ÞTH ßss æae ðd øo þth ĐD đd ĦH ħh ıi ĲIJ ĳij ĸq ĿL ŀl ŁL łl ŉ'n ŊN ŋn ŒOE œoe ŦT ŧt ſs ƀb ƁB
ƂB ƃb ƇC ƈc ƉD ƊD ƋD ƌd ƐE ƑF ƒf ƓG ƕhv ƖI ƗI ƘK ƙk ƚl ƝN ƞn ƢOI ƣoi ƤP ƥp ƫt ƬT ƭt ƮT ƲV ƳY ƴy ƵZ ƶz
ǄDZ ǅDz ǆdz ǇLJ ǈLj ǉlj ǊNJ ǋNj ǌnj ǤG ǥg ǱDZ ǲDz ǳdz ȡd ȤZ ȥz ȴl ȵn ȶt ȷj ȸdb ȹqp ȺA ȻC ȼc ȽL ȾT ȿs ɀz
ɃB ɄU ɆE ɇe ɈJ ɉj ɌR ɍr ɎY ɏy ɓb ɕc ɖd ɗd ɛe ɟj ɠg ɡg ɢG ɦh ɧh ɨi ɪI ɫl ɬl ɭl ɱm ɲn ɳn ɴN ɶOE ɼr ɽr ɾr
ʀR ʂs ʈt ʉu ʋv ʏY ʐz ʑz ʙB ʛG ʜH ʝj ʟL ʠq ʣdz ʥdz ʦts ʪls ʫlz ᴀA ᴁAE ᴃB ᴄC ᴅD ᴆD ᴇE ᴊJ ᴋK ᴌL ᴍM ᴏO ᴘP ᴛT
ᴜU ᴠV ᴡW ᴢZ ᵫue ᵬb ᵭd ᵮf ᵯm ᵰn ᵱp ᵲr ᵳr ᵴs ᵵt ᵶz ᵺth ᵻI ᵽp ᵾU ᶀb ᶁd ᶂf ᶃg ᶄk ᶅl ᶆm ᶇn ᶈp ᶉr ᶊs ᶌv ᶍx ᶎz
ᶏa ᶑd ᶒe ᶓe ᶖi ᶙu ẚa ẜs ẝs ẞSS ỺLL ỻll ỼV ỽv ỾY ỿy ⱠL ⱡl ⱢL ⱣP ⱤR ⱥa ⱦt ⱧH ⱨh ⱩK ⱪk ⱫZ ⱬz ⱮM ⱱv ⱲW ⱳw ⱴv
ⱸe ⱺo ⱾS ⱿZ ꜰF ꜱS ꜲAA ꜳaa ꜴAO ꜵao ꜶAU ꜷau ꜸAV ꜹav ꜺAV ꜻav ꜼAY ꜽay ꝀK ꝁk ꝂK ꝃk ꝄK ꝅk ꝆL ꝇl ꝈL ꝉl ꝊO ꝋo ꝌO
ꝍo ꝎOO ꝏoo ꝐP ꝑp ꝒP ꝓp ꝔP ꝕp ꝖQ ꝗq ꝘQ ꝙq ꝞV ꝟv ꝠVY ꝡvy ꝤTH ꝥth ꝦTH ꝧth ꝱd ꝲl ꝳm ꝴn ꝵr ꝶR ꝷt ꝹD ꝺd ꝻF ꝼf
ꞆT ꞇt ꞐN ꞑn ꞒC ꞓc ꞠG ꞡg ꞢK ꞣk ꞤN ꞥn ꞦR ꞧr ꞨS ꞩs ꞪH ﬀff ﬁfi ﬂfl ﬃffi ﬄffl ﬅst ﬆst ＡA ＢB ＣC ＤD ＥE ＦF ＧG ＨH
ＩI ＪJ ＫK ＬL ＭM ＮN ＯO ＰP ＱQ ＲR ＳS ＴT ＵU ＶV ＷW ＸX ＹY ＺZ ａa ｂb ｃc ｄd ｅe ｆf ｇg ｈh ｉi ｊj ｋk ｌl ｍm ｎn ｏo ｐp ｑq
ｒr ｓs ｔt ｕu ｖv ｗw ｘx ｙy ｚz ℂC ℊg ℋH ℌx ℍH ℎh ℐI ℑI ℒL ℓl ℕN ℙP ℚQ ℛR ℜR ℝR ℤZ ℨZ ℬB ℭC ℯe ℰE ℱF ℳM ℴo ℹi
ⅅD ⅆd ⅇe ⅈi ⅉj ʹ' ʺ" ʻ' ʼ' ʽ' ˈ' ˋ` ˆ^ ː:
"#;

/// The marks of other blocks are part of the spelling, as in Hindi, Thai and
/// Japanese.
fn is_accent(c: char) -> bool {
    ('\u{300}'..='\u{36F}').contains(&c)
}

struct Letters {
    plain: FxHashMap<char, String>,
    /// The letters whose plain form starts with the key.
    first: FxHashMap<char, Vec<char>>,
    /// The letters whose plain form has the key further on: `ß` for `s`.
    later: FxHashMap<char, Vec<char>>,
}

fn letters() -> &'static Letters {
    static L: OnceLock<Letters> = OnceLock::new();
    L.get_or_init(|| {
        let ascii: FxHashMap<char, &str> = LATIN_ASCII
            .split_whitespace()
            .filter_map(|t| Some((t.chars().next()?, &t[t.chars().next()?.len_utf8()..])))
            .collect();
        let nfd = icu_normalizer::DecomposingNormalizerBorrowed::new_nfd();
        let mut l = Letters {
            plain: FxHashMap::default(),
            first: FxHashMap::default(),
            later: FxHashMap::default(),
        };
        for c in ('\u{80}'..=char::MAX).filter(|c| c.is_alphabetic() && !is_accent(*c)) {
            let mut base = String::new();
            if nfd.normalize_iter(std::iter::once(c)).any(is_accent) {
                base.extend(
                    nfd.normalize_iter(std::iter::once(c))
                        .filter(|x| !is_accent(*x)),
                );
            } else {
                base.push(c);
            }
            let plain: String = base
                .chars()
                .map(|b| {
                    ascii
                        .get(&b)
                        .map_or_else(|| b.to_string(), |s| s.to_string())
                })
                .collect();
            if plain.chars().eq([c]) {
                continue;
            }
            for (i, p) in plain.chars().enumerate() {
                (if i == 0 { &mut l.first } else { &mut l.later })
                    .entry(p)
                    .or_default()
                    .push(c);
            }
            l.plain.insert(c, plain);
        }
        l
    })
}

/// `s` without accents.
pub fn plain(s: &str) -> Cow<'_, str> {
    if s.is_ascii() {
        return Cow::Borrowed(s);
    }
    let l = letters();
    let Some(from) = s
        .char_indices()
        .find(|(_, c)| !c.is_ascii() && (is_accent(*c) || l.plain.contains_key(c)))
        .map(|(i, _)| i)
    else {
        return Cow::Borrowed(s);
    };
    let mut out = String::with_capacity(s.len());
    out.push_str(&s[..from]);
    for c in s[from..].chars() {
        match l.plain.get(&c) {
            _ if c.is_ascii() => out.push(c),
            Some(p) => out.push_str(p),
            None if is_accent(c) => {}
            None => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// The letters that lose an accent, with their plain form.
pub fn changed() -> impl Iterator<Item = (char, &'static str)> {
    letters().plain.iter().map(|(&c, p)| (c, p.as_str()))
}

/// Byte strings one of which a text starts with when its plain form starts
/// with one of `plain`, of which the first two letters count. With `inside`
/// the plain form may hold them anywhere, and the text is read from the letter
/// where they start. None when one of `plain` does not hold a whole letter.
pub fn starts(plain: &[Vec<u8>], inside: bool) -> Option<Vec<Vec<u8>>> {
    let mut heads = std::collections::BTreeSet::new();
    for p in plain {
        let whole = std::str::from_utf8(p).map_or_else(|e| e.valid_up_to(), str::len);
        let head: String = std::str::from_utf8(&p[..whole])
            .ok()?
            .chars()
            .take(2)
            .collect();
        if head.is_empty() {
            return None;
        }
        heads.insert(head);
    }
    Some(heads.iter().flat_map(|h| starts_of(h, inside)).collect())
}

fn starts_of(head: &str, inside: bool) -> Vec<Vec<u8>> {
    let l = letters();
    let bytes = |s: &str, c: char| format!("{s}{c}").into_bytes();
    let of =
        |m: &'static FxHashMap<char, Vec<char>>, c: char| m.get(&c).into_iter().flatten().copied();
    let mut it = head.chars();
    let Some(a) = it.next() else {
        return Vec::new();
    };
    let marks = |s: &str| [0xCC, 0xCD].map(|m| [s.as_bytes(), &[m]].concat());
    let mut out: Vec<Vec<u8>> = of(&l.first, a).map(|c| bytes("", c)).collect();
    if inside {
        out.extend(of(&l.later, a).map(|c| bytes("", c)));
    } else {
        out.extend(marks(""));
    }
    let a = a.to_string();
    match it.next() {
        Some(b) => {
            out.push(bytes(&a, b));
            out.extend(of(&l.first, b).map(|c| bytes(&a, c)));
            out.extend(marks(&a));
        }
        None => out.push(a.into_bytes()),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_letters() {
        for (s, want) in [
            ("Zürich", "Zurich"),
            ("Zu\u{308}rich", "Zurich"),
            ("Łódź", "Lodz"),
            ("Tromsø", "Tromso"),
            ("Diyarbakır", "Diyarbakir"),
            ("İstanbul", "Istanbul"),
            ("Straße", "Strasse"),
            ("Ærø", "AEro"),
            ("Þingvellir", "THingvellir"),
            ("Hồ Chí Minh", "Ho Chi Minh"),
            ("Αθήνα", "Αθηνα"),
            ("Орёл", "Орел"),
            ("Zurich", "Zurich"),
            ("日本", "日本"),
            ("ガ", "ガ"),
            ("हिन्दी", "हिन्दी"),
            ("ไทย", "ไทย"),
            ("서울", "서울"),
        ] {
            assert_eq!(plain(s), want);
        }
        for (c, p) in changed() {
            assert!(!p.is_empty() && plain(p) == p, "{c} {p}");
        }
    }
}
