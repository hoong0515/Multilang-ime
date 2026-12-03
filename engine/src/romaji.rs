//! IME 방식 로마자 입력 -> 히라가나 (ime_v0/romaji.py의 parse 이식).

use std::collections::HashMap;
use std::sync::OnceLock;

const BASE: &str = "
あa いi うu えe おo かka きki くku けke こko さsa しshi すsu せse そso たta ちchi つtsu てte とto
なna にni ぬnu ねne のno はha ひhi ふfu へhe ほho まma みmi むmu めme もmo やya ゆyu よyo
らra りri るru れre ろro わwa をwo がga ぎgi ぐgu げge ごgo ざza じji ずzu ぜze ぞzo
だda ぢdi づdu でde どdo ばba びbi ぶbu べbe ぼbo ぱpa ぴpi ぷpu ぺpe ぽpo ゔvu
きゃkya きゅkyu きょkyo しゃsha しゅshu しょsho ちゃcha ちゅchu ちょcho にゃnya にゅnyu にょnyo
ひゃhya ひゅhyu ひょhyo みゃmya みゅmyu みょmyo りゃrya りゅryu りょryo ぎゃgya ぎゅgyu ぎょgyo
じゃja じゅju じょjo びゃbya びゅbyu びょbyo ぴゃpya ぴゅpyu ぴょpyo ぢゃdya ぢゅdyu ぢょdyo
しぇshe ちぇche じぇje ふぁfa ふぃfi ふぇfe ふぉfo てぃthi でぃdhi でゅdhu うぃwi うぇwe うぉwho
ゔぁva ゔぃvi ゔぇve ゔぉvo つぁtsa
ぁxa ぃxi ぅxu ぇxe ぉxo ゃxya ゅxyu ょxyo ゎxwa ゐwi ゑwe
";

const EXTRA: &[(&str, &str)] = &[
    ("si", "し"), ("ti", "ち"), ("tu", "つ"), ("hu", "ふ"), ("zi", "じ"), ("di", "ぢ"), ("du", "づ"),
    ("sya", "しゃ"), ("syu", "しゅ"), ("syo", "しょ"), ("tya", "ちゃ"), ("tyu", "ちゅ"), ("tyo", "ちょ"),
    ("cya", "ちゃ"), ("cyu", "ちゅ"), ("cyo", "ちょ"), ("jya", "じゃ"), ("jyu", "じゅ"), ("jyo", "じょ"),
    ("zya", "じゃ"), ("zyu", "じゅ"), ("zyo", "じょ"), ("la", "ぁ"), ("li", "ぃ"), ("lu", "ぅ"), ("le", "ぇ"), ("lo", "ぉ"),
    ("xtu", "っ"), ("ltu", "っ"), ("xtsu", "っ"), ("lya", "ゃ"), ("lyu", "ゅ"), ("lyo", "ょ"), ("nn", "ん"), ("n'", "ん"),
    ("ca", "か"), ("cu", "く"), ("co", "こ"), ("qa", "くぁ"), ("ye", "いぇ"), ("wu", "う"),
];

struct Table {
    map: HashMap<String, String>,
    max_len: usize,
}

fn table() -> &'static Table {
    static T: OnceLock<Table> = OnceLock::new();
    T.get_or_init(|| {
        // Python: KANA_TO_ROMAJI(가나->로마자)를 순서대로 뒤집어 같은 로마자는 나중 것이 남는다 (wi -> ゐ, we -> ゑ)
        let mut map: HashMap<String, String> = HashMap::new();
        for item in BASE.split_whitespace() {
            let kana: String = item.chars().filter(|c| !c.is_ascii()).collect();
            let roma: String = item.chars().filter(|c| c.is_ascii()).collect();
            map.insert(roma, kana);
        }
        for (r, k) in EXTRA {
            map.insert(r.to_string(), k.to_string());
        }
        let max_len = map.keys().map(|k| k.chars().count()).max().unwrap_or(1);
        Table { map, max_len }
    })
}

fn is_vowel(c: char) -> bool {
    matches!(c, 'a' | 'i' | 'u' | 'e' | 'o')
}

#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    pub kana: String,
    /// 가나가 되지 못한 로마자 글자 수
    pub leftover: usize,
}

pub fn parse(keys: &str) -> Parsed {
    let t = table();
    let orig: Vec<char> = keys.chars().collect();
    let s: Vec<char> = keys.to_lowercase().chars().collect();
    let mut out = String::new();
    let mut left = 0;
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if c == '-' {
            out.push('ー');
            i += 1;
            continue;
        }
        // 같은 자음 두 번 (n 제외) -> っ
        if i + 1 < s.len() && c == s[i + 1] && c.is_alphabetic() && !is_vowel(c) && c != 'n' {
            out.push('っ');
            i += 1;
            continue;
        }
        if c == 'n' && i + 1 < s.len() && !is_vowel(s[i + 1]) && !matches!(s[i + 1], 'y' | 'n' | '\'') {
            out.push('ん');
            i += 1;
            continue;
        }
        let mut matched = false;
        let maxl = t.max_len.min(s.len() - i);
        for l in (1..=maxl).rev() {
            let piece: String = s[i..i + l].iter().collect();
            if let Some(k) = t.map.get(&piece) {
                out.push_str(k);
                i += l;
                matched = true;
                break;
            }
        }
        if !matched {
            if c == 'n' && i == s.len() - 1 {
                out.push('ん');
            } else {
                out.push(orig.get(i).copied().unwrap_or(c));
                left += 1;
            }
            i += 1;
        }
    }
    Parsed { kana: out, leftover: left }
}

fn kana_to_romaji() -> &'static HashMap<String, String> {
    static T: OnceLock<HashMap<String, String>> = OnceLock::new();
    T.get_or_init(|| {
        let mut map = HashMap::new();
        for item in BASE.split_whitespace() {
            let kana: String = item.chars().filter(|c| !c.is_ascii()).collect();
            let roma: String = item.chars().filter(|c| c.is_ascii()).collect();
            map.insert(kana, roma);
        }
        map
    })
}

/// 히라가나 → 표준(헵번식) 로마자. 언어 모델을 학습한 철자와 같다 (ime_v0/romaji.py `to_romaji` 이식).
/// `ti`·`tu`·`si`·`zyo`·`li` 같은 다른 철자로 친 입력을 학습 철자로 맞춰 일본어 점수를 매길 때 쓴다.
pub fn to_romaji(kana: &str) -> String {
    let t = kana_to_romaji();
    let s: Vec<char> = kana.chars().collect();
    let look = |i: usize| -> Option<(String, usize)> {
        for l in [2usize, 1] {
            if i + l <= s.len() {
                let piece: String = s[i..i + l].iter().collect();
                if let Some(r) = t.get(&piece) {
                    return Some((r.clone(), l));
                }
            }
        }
        None
    };
    let mut out = String::new();
    let mut sokuon = false;
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if c == 'っ' {
            sokuon = true;
            i += 1;
            continue;
        }
        let piece = if let Some((r, l)) = look(i) {
            i += l;
            r
        } else {
            let p = match c {
                'ん' => {
                    let nxt = look(i + 1).map(|(r, _)| r).unwrap_or_default();
                    let first = nxt.chars().next();
                    if first.is_none_or(|f| is_vowel(f) || f == 'y' || f == 'n') { "nn".to_string() } else { "n".to_string() }
                }
                'ー' => "-".to_string(),
                _ => c.to_string(),
            };
            i += 1;
            p
        };
        let piece = if sokuon {
            sokuon = false;
            match piece.chars().next() {
                Some(f) if f.is_ascii_alphabetic() && !is_vowel(f) => format!("{f}{piece}"),
                _ => format!("xtu{piece}"),
            }
        } else {
            piece
        };
        out.push_str(&piece);
    }
    if sokuon {
        out.push_str("xtu");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_romaji_canonical() {
        for (keys, canon) in [
            // 학습 데이터 철자: 끝·모음 앞의 ん은 nn
            ("tikara", "chikara"), ("tukue", "tsukue"), ("sinbun", "shinbunn"), ("zisyo", "jisho"), ("huzi", "fuji"),
            ("tyotto", "chotto"), ("kotti", "kocchi"), ("liuli", "xiwi"), ("konnnichiha", "konnnichiha"), ("ko-hi-", "ko-hi-"),
        ] {
            assert_eq!(to_romaji(&parse(keys).kana), canon, "{keys}");
        }
    }

    #[test]
    fn parse_cases() {
        for (keys, kana) in [
            ("kyou", "きょう"), ("konnnichiha", "こんにちは"), ("konnichiha", "こんいちは"), ("shinbun", "しんぶん"),
            ("kitte", "きって"), ("sinbunn", "しんぶん"), ("ko-hi-", "こーひー"), ("tukutta", "つくった"),
        ] {
            let p = parse(keys);
            assert_eq!(p.kana, kana, "{keys}");
            assert_eq!(p.leftover, 0, "{keys}");
        }
        assert!(parse("strength").leftover > 0);
    }
}
