//! 연결(TIP 인스턴스) 하나의 조합 상태와 키 처리.
//!
//! 키 설계 (docs/v1-tsf-frontend.md):
//! - 왼쪽 Shift 탭: 후보창 열기(2위 선택) / 다음 후보
//! - 숫자 1~5: 후보창이 열려 있으면 그 후보를 고르고 창을 닫는다 (확정은 Space·Enter)
//! - Space: 확정 + 공백 (일본어로 끝나면 공백 없이), Enter: 확정
//! - Backspace: 후보창이 있으면 닫고 친 키 그대로(로마자), 없으면 직전에 친 키 하나 지우기
//! - Esc: 후보창이 열려 있으면 닫기, 아니면 친 키 그대로 보기 → 한 번 더 누르면 조합 취소
//! - 후보창이 열린 채 글자를 치면 고른 후보로 확정하고 새 조합을 시작한다
//!
//! 일본어 (M4):
//! - 일본어 구간은 로마자→가나로 판정하고, 가나가 완성되면 Mozc 변환 결과(한자)를 보여준다.
//! - Shift 탭: 일본어 토큰이면 Mozc 후보를 먼저, 그 뒤에 다른 언어 후보.
//! - 확정: 일본어 구간은 Mozc로 확정해 Mozc 학습이 일어나게 한다.
//! - 일본어 문맥의 기호: . , [ ] / ? ! → 。、「」・？！, 글자 뒤 '-' → ー (단어 안. 앞 단어가 가나로 온전히 읽히면 영어로 판정돼도)
//! - 발음대로 친 장음(koohii)은 ー로 바꾼 후보(コーヒー)를 가나 후보 뒤에 더한다
//! - 영어 토큰에는 전각 후보(ｇｏ)를 덧붙인다.
//!
//! 확정한 형태는 학습 기록(여러 앱이 공유, 파일에 저장)에 쌓여 다음 판정에 반영된다.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use engine::detector::{Candidate, Detector, Form, Lang, SharedHistory};
use engine::hangul::compose;
use engine::model::Models;
use engine::romaji::parse;
use ipc::{CandidateList, Key, PreeditSegment, Response};

const MAX_CANDIDATES: usize = 160;
/// 후보창 한 쪽의 후보 수 (숫자 1~9로 고른다)
const PAGE: usize = 9;
/// 언어별 후보 수 상한 (Mozc 후보, 한자)
const MAX_JA: usize = 100;
/// 발음대로 친 장음(koohii)을 ー로 바꾼 읽기의 Mozc 후보 수 (가타카나 다음에)
const MAX_LONG_JA: usize = 3;
const MAX_HANJA: usize = 40;
const PICK_KEYS: u16 = PAGE as u16; // 숫자 1~9 (지금 쪽 안에서)
/// 낱자로 흔히 쓰는 자모 (ㅋㅋ, ㅎㅎ, ㅠㅠ 등). 이것만 남는 후보는 정상 후보로 본다.
const EXPRESSIVE_JAMO: &str = "ㅋㅎㅠㅜㄷㅇㄱㅅㅂㅈㄴㅊ";
const MOZC_RETRY: Duration = Duration::from_secs(30);
const FULLWIDTH: &str = "전각";
const HANJA: &str = "漢";
const SYMBOL: &str = "기호";
/// 전각 로마자·기호 변형의 묶음. 언어 묶음과 섞이지 않게 후보창 맨 뒤에 둔다 (Tab으로 오간다).
const SYM_GROUP: &str = "sym";
const VK_DELETE: u16 = 0x2E;
/// 가나 후보 표시 (후보창 일본어 묶음 맨 앞)
const HIRAGANA: &str = "ひらがな";
const KATAKANA: &str = "カタカナ";
const HALF_KANA: &str = "半角カナ";

/// 발음대로 친 장음을 ー로 바꾼 로마자 (koohii → ko-hi-, raamen → ra-men). 같은 모음이 이어질 때만.
/// 가타카나 외래어 후보를 위한 것이라 ou·ei는 바꾸지 않는다 (とうきょう 같은 고유어가 많다).
fn long_vowel_keys(keys: &str) -> Option<String> {
    let cs: Vec<char> = keys.chars().collect();
    let mut out = String::with_capacity(keys.len());
    let mut changed = false;
    for (i, &c) in cs.iter().enumerate() {
        let v = c.to_ascii_lowercase();
        if i > 0 && matches!(v, 'a' | 'i' | 'u' | 'e' | 'o') && cs[i - 1].to_ascii_lowercase() == v {
            out.push('-');
            changed = true;
        } else {
            out.push(c);
        }
    }
    changed.then_some(out)
}

fn is_kana_label(l: &str) -> bool {
    l == HIRAGANA || l == KATAKANA || l == HALF_KANA
}

/// 히라가나 → 가타카나 (그 밖의 글자는 그대로).
fn to_katakana(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{3041}'..='\u{3096}' | '\u{309D}' | '\u{309E}' => char::from_u32(c as u32 + 0x60).unwrap_or(c),
            _ => c,
        })
        .collect()
}

/// 가타카나 → 반각 가타카나 (탁점·반탁점은 따로 붙인다).
fn to_halfwidth_katakana(s: &str) -> String {
    const BASE: &str = "ｧｱｨｲｩｳｪｴｫｵｶｶｷｷｸｸｹｹｺｺｻｻｼｼｽｽｾｾｿｿﾀﾀﾁﾁｯﾂﾂﾃﾃﾄﾄﾅﾆﾇﾈﾉﾊﾊﾊﾋﾋﾋﾌﾌﾌﾍﾍﾍﾎﾎﾎﾏﾐﾑﾒﾓｬﾔｭﾕｮﾖﾗﾘﾙﾚﾛﾜﾜｲｴｦﾝｳｶｹ";
    // ァ(30A1)..ヶ(30F6) 각 글자의 반각 + 탁점(1)/반탁점(2)
    const MARK: &str = "00000000000101010101010101010101010010101000000120120120120120000000000000000000000100";
    let base: Vec<char> = BASE.chars().collect();
    let mark: Vec<u8> = MARK.bytes().collect();
    let mut out = String::new();
    for c in s.chars() {
        let i = (c as u32).wrapping_sub(0x30A1) as usize;
        match c {
            '\u{30A1}'..='\u{30F6}' if i < base.len() => {
                out.push(base[i]);
                match mark.get(i) {
                    Some(b'1') => out.push('ﾞ'),
                    Some(b'2') => out.push('ﾟ'),
                    _ => {}
                }
            }
            'ー' => out.push('ｰ'),
            '・' => out.push('･'),
            '。' => out.push('｡'),
            '、' => out.push('､'),
            '「' => out.push('｢'),
            '」' => out.push('｣'),
            '\u{30F7}' => out.push_str("ﾜﾞ"),
            '\u{30FA}' => out.push_str("ｦﾞ"),
            _ => out.push(c),
        }
    }
    out
}

/// 사용자 사전 후보의 표시·묶음 이름
const DICT: &str = "사전";
/// 후보창에서 직접 고른 확정은 판정 학습에 이만큼 친 것으로 남긴다 (그냥 확정은 1).
/// 보너스는 history × ln(1+횟수)라 1번 → +2.8, 3번 → +5.5 (history 4.0 기준).
const PICK_WEIGHT: u32 = 3;
const VK_TAB: u16 = 0x09;

const VK_BACK: u16 = 0x08;
const VK_RETURN: u16 = 0x0D;
const VK_ESCAPE: u16 = 0x1B;
const VK_SPACE: u16 = 0x20;
const VK_OEM_MINUS: u16 = 0xBD;
const VK_LEFT: u16 = 0x25;
const VK_UP: u16 = 0x26;
const VK_RIGHT: u16 = 0x27;
const VK_DOWN: u16 = 0x28;
const VK_PRIOR: u16 = 0x21; // Page Up
const VK_NEXT: u16 = 0x22; // Page Down

/// 선택 위치가 있는 쪽의 첫 후보 위치.
fn page_start(sel: usize) -> usize {
    sel / PAGE * PAGE
}

/// Page Down / Page Up: 다음(이전) 쪽의 첫 후보로 (끝에서는 처음으로 돈다).
fn page_move(sel: usize, n: usize, forward: bool) -> usize {
    if n == 0 {
        return 0;
    }
    let last_page = page_start(n - 1);
    let cur = page_start(sel);
    if forward {
        if cur >= last_page { 0 } else { cur + PAGE }
    } else if cur == 0 {
        last_page
    } else {
        cur - PAGE
    }
}

/// 후보 목록에서 지금 쪽만 잘라 보낸다.
fn page_list(items: Vec<String>, labels: Vec<String>, sel: usize) -> CandidateList {
    let n = items.len();
    let start = page_start(sel).min(n);
    let end = (start + PAGE).min(n);
    let pages = n.div_ceil(PAGE);
    CandidateList {
        items: items[start..end].to_vec(),
        labels: labels.get(start..end.min(labels.len())).map(|l| l.to_vec()).unwrap_or_default(),
        selected: sel - start,
        page: if pages > 1 { start / PAGE + 1 } else { 0 },
        pages: if pages > 1 { pages } else { 0 },
    }
}

// ---------------------------------------------------------------- Mozc 연결

/// Mozc 서버 상태 (백엔드 전체에서 하나). 서버 실행은 별도 스레드에서만 한다.
#[derive(Clone, Copy, PartialEq, Debug)]
enum MozcState {
    Idle,
    Launching,
    Ready,
    Failed(Instant),
}

static MOZC: std::sync::Mutex<MozcState> = std::sync::Mutex::new(MozcState::Idle);

/// 서버를 백그라운드에서 띄운다 (이미 띄우는 중이거나 준비됐으면 아무것도 안 한다).
pub fn start_mozc(server: &std::path::Path) {
    let Ok(mut st) = MOZC.lock() else { return };
    if matches!(*st, MozcState::Launching | MozcState::Ready) {
        return;
    }
    *st = MozcState::Launching;
    drop(st);
    let server = server.to_path_buf();
    std::thread::spawn(move || {
        let t = Instant::now();
        let r = mozc::Client::connect_or_launch(&server).and_then(mozc::Session::new);
        let next = match r {
            Ok(_) => {
                crate::log(&format!("mozc: ready in {} ms", t.elapsed().as_millis()));
                MozcState::Ready
            }
            Err(e) => {
                crate::log(&format!("mozc: launch failed: {e:?}"));
                MozcState::Failed(Instant::now())
            }
        };
        if let Ok(mut st) = MOZC.lock() {
            *st = next;
        }
    });
}

/// 준비됐는가. 아직이면 (필요하면 다시) 백그라운드 실행을 건다.
fn mozc_ready(server: &std::path::Path) -> bool {
    let st = MOZC.lock().map(|s| *s).unwrap_or(MozcState::Idle);
    match st {
        MozcState::Ready => true,
        MozcState::Launching => false,
        MozcState::Failed(t) if t.elapsed() < MOZC_RETRY => false,
        _ => {
            start_mozc(server);
            false
        }
    }
}

/// 연결이 끊겼다 (서버가 죽었을 수 있다): 다시 띄우게 한다.
fn mozc_lost(server: &std::path::Path) {
    if let Ok(mut st) = MOZC.lock() {
        if *st == MozcState::Ready {
            *st = MozcState::Idle;
        }
    }
    start_mozc(server);
}

const NOUN_KEYS: &str = "kore";
const NOUN_KANA: &str = "これ";

/// 변환 결과 첫 문절에서 자리표시 これ를 떼어 낸다. 첫 문절이 これ로 시작하지 않으면 None.
fn strip_noun(c: &mozc::Conversion) -> Option<mozc::Conversion> {
    let first = c.segments.first()?;
    if !first.starts_with(NOUN_KANA) || !c.readings.first()?.starts_with(NOUN_KANA) {
        return None;
    }
    let mut out = c.clone();
    let rest = first[NOUN_KANA.len()..].to_string();
    let rest_reading = c.readings[0][NOUN_KANA.len()..].to_string();
    if rest.is_empty() {
        // これ가 따로 한 문절: 그 문절과 그 후보를 버린다
        out.segments.remove(0);
        out.readings.remove(0);
        out.candidates.clear();
    } else {
        out.segments[0] = rest;
        out.readings[0] = rest_reading;
        out.candidates = c
            .candidates
            .iter()
            .filter_map(|(id, v)| v.strip_prefix(NOUN_KANA).filter(|r| !r.is_empty()).map(|r| (*id, r.to_string())))
            .collect();
    }
    Some(out)
}

/// Mozc 서버와의 연결 (없거나 실패하면 가나로 대신 보인다).
///
/// 지연: 가나를 통째로 넣는 UPDATE_COMPOSITION은 약 14 ms라, Mozc 조합을 우리 로마자 키와 맞춰 두고
/// 새로 친 키만 보낸다 (키 0.5 ms + 변환 0.5 ms + 변환 취소 0.5 ms). 앞부분이 달라지면 지우고 다시 보낸다.
pub struct MozcBridge {
    server: Option<PathBuf>,
    session: Option<mozc::Session>,
    failed_at: Option<Instant>,
    cache: HashMap<String, mozc::Conversion>,
    /// 지금 Mozc 조합에 들어 있는 로마자 키. None이면 조합 상태를 모른다 (다음에 지우고 다시 보낸다).
    typed: Option<String>,
    /// false면 확정해도 Mozc가 학습하지 않는다 (샌드박스·낮은 무결성 클라이언트).
    learn: bool,
    /// 앞 문맥: 바로 전에 확정한 일본어 (Mozc preceding_text). 바뀌면 변환 캐시를 비운다.
    context: Option<String>,
}

/// Mozc의 조합 문자열과 우리 가나가 같은가. Mozc는 끝의 n을 전각 'ｎ'으로 두었다가 변환할 때 ん으로 바꾼다.
fn same_kana(mozc: &str, ours: &str) -> bool {
    if mozc == ours {
        return true;
    }
    match (mozc.strip_suffix(['ｎ', 'n']), ours.strip_suffix('ん')) {
        (Some(m), Some(o)) => m == o,
        _ => false,
    }
}

impl MozcBridge {
    pub fn new(server: Option<PathBuf>) -> Self {
        Self { server, session: None, failed_at: None, cache: HashMap::new(), typed: None, learn: true, context: None }
    }

    /// 앞 문맥을 바꾼다 (None: 없음). 같은 가나도 문맥에 따라 변환이 달라지므로 캐시를 비운다.
    pub fn set_context(&mut self, ctx: Option<String>) {
        if self.context == ctx {
            return;
        }
        self.context = ctx.clone();
        self.cache.clear();
        if let Some(s) = self.session.as_mut() {
            s.preceding_text = ctx;
        }
    }

    fn ensure(&mut self) -> bool {
        if self.session.is_some() {
            return true;
        }
        let Some(server) = self.server.clone() else {
            if self.failed_at.is_none() {
                crate::log("mozc: no server bundled (kana only)");
                self.failed_at = Some(Instant::now());
            }
            return false;
        };
        // 키 처리 중에는 서버를 띄우지 않는다 (TIP는 200 ms만 기다린다). 준비될 때까지 가나로 보인다.
        if !mozc_ready(&server) {
            return false;
        }
        match mozc::Client::attach(&server).and_then(mozc::Session::new) {
            Ok(mut s) => {
                s.preceding_text = self.context.clone();
                crate::log("mozc: connected");
                self.session = Some(s);
                self.typed = None;
                true
            }
            Err(e) => {
                crate::log(&format!("mozc: connect failed: {e:?}"));
                mozc_lost(&server);
                false
            }
        }
    }

    /// Mozc 사용자 학습을 지운다 (서버가 준비돼 있을 때).
    pub fn clear_learning(&mut self) {
        self.cache.clear();
        if !self.ensure() {
            crate::log("mozc: not ready, learning not cleared");
            return;
        }
        if let Some(s) = self.session.as_mut() {
            if let Err(e) = s.clear_learning() {
                self.drop_session("clear learning", e);
            }
        }
    }

    fn drop_session(&mut self, why: &str, e: mozc::Error) {
        crate::log(&format!("mozc: {why} failed: {e:?}"));
        self.session = None;
        self.typed = None;
        if let Some(server) = &self.server {
            mozc_lost(server);
        }
    }

    /// Mozc 조합을 keys(가나 kana)로 맞춘다.
    fn sync(s: &mut mozc::Session, typed: &mut Option<String>, kana: &str, keys: &str) -> mozc::Result<()> {
        let keys = keys.to_lowercase();
        let rest = match typed.as_deref() {
            Some(t) if keys.starts_with(t) => keys[t.len()..].to_string(),
            _ => {
                s.revert()?;
                keys.clone()
            }
        };
        *typed = None;
        if !rest.is_empty() {
            let comp = s.type_keys(&rest)?;
            if !same_kana(&comp, kana) {
                // 로마자 해석이 다르면 가나를 통째로 넣는다 (느린 길)
                crate::log(&format!("mozc: slow path, mozc {comp:?} vs ours {kana:?} (keys {keys:?})"));
                s.revert()?;
                s.set_composition(kana)?;
                return Ok(()); // typed = None: 다음에 다시 맞춘다
            }
        }
        *typed = Some(keys);
        Ok(())
    }

    /// 가나의 변환 결과 (캐시). keys는 그 가나를 만든 로마자.
    pub fn conversion(&mut self, kana: &str, keys: &str) -> Option<mozc::Conversion> {
        if let Some(c) = self.cache.get(kana) {
            return Some(c.clone());
        }
        if !self.ensure() {
            return None;
        }
        let s = self.session.as_mut()?;
        let typed = &mut self.typed;
        let r = (|| -> mozc::Result<mozc::Conversion> {
            Self::sync(s, typed, kana, keys)?;
            let c = s.convert_current()?;
            s.cancel_conversion()?; // 조합 상태로 돌아가 다음 키를 이어 받는다
            Ok(c)
        })();
        match r {
            Ok(c) => {
                self.cache.insert(kana.to_string(), c.clone());
                Some(c)
            }
            Err(e) => {
                self.drop_session("convert", e);
                None
            }
        }
    }

    /// 영단어 뒤의 일본어 구간(조사로 시작)은 앞에 자리표시 명사 これ를 붙여 변환하고 떼어 낸다.
    /// (Mozc가 조사로 시작하는 문자열을 혼자 변환하면 に→二 같은 오변환이 난다: Youtube|二動画を上げた)
    pub fn conversion_ctx(&mut self, kana: &str, keys: &str, after_noun: bool) -> Option<mozc::Conversion> {
        if after_noun {
            if let Some(c) = self.conversion(&format!("{NOUN_KANA}{kana}"), &format!("{NOUN_KEYS}{keys}")) {
                if let Some(c) = strip_noun(&c) {
                    return Some(c);
                }
            }
        }
        self.conversion(kana, keys)
    }

    pub fn commit_ctx(&mut self, kana: &str, keys: &str, pick: Option<i32>, after_noun: bool) -> Option<String> {
        if after_noun {
            let t = self.commit(&format!("{NOUN_KANA}{kana}"), &format!("{NOUN_KEYS}{keys}"), pick)?;
            return t.strip_prefix(NOUN_KANA).map(str::to_string);
        }
        self.commit(kana, keys, pick)
    }

    /// Mozc로 확정한다 (학습). pick은 첫 문절 후보 id.
    /// 학습하지 않는 연결이면 확정(submit) 대신 조합을 버리고 None (호출한 쪽은 보이던 글자를 쓴다).
    pub fn commit(&mut self, kana: &str, keys: &str, pick: Option<i32>) -> Option<String> {
        if !self.ensure() {
            return None;
        }
        if !self.learn {
            let r = self.session.as_mut()?.revert();
            self.typed = Some(String::new());
            if let Err(e) = r {
                self.drop_session("revert", e);
            }
            return None;
        }
        let s = self.session.as_mut()?;
        let typed = &mut self.typed;
        let r = (|| -> mozc::Result<String> {
            Self::sync(s, typed, kana, keys)?;
            *typed = Some(String::new()); // 확정하면 조합이 빈다
            s.convert_current()?;
            if let Some(id) = pick {
                s.select(id)?;
            }
            s.submit()
        })();
        self.cache.clear(); // 학습으로 결과가 바뀔 수 있다
        match r {
            Ok(t) if !t.is_empty() => Some(t),
            Ok(_) => None,
            Err(e) => {
                self.drop_session("commit", e);
                None
            }
        }
    }
}

// ---------------------------------------------------------------- 후보

/// 화면에 보일 후보: 판정 후보 + 구간별 표시 텍스트 (+ Mozc 후보 id).
#[derive(Clone, Debug)]
struct Choice {
    cand: Candidate,
    texts: Vec<String>,
    mozc_pick: Option<i32>,
    label: String,
    /// 후보창에서 Tab으로 건너뛰는 묶음 (en, ko, ja, mix, 기호 종류 등)
    group: String,
}

impl Choice {
    fn text(&self) -> String {
        self.texts.concat()
    }
}

fn label(c: &Candidate) -> String {
    c.form.iter().map(|(l, _)| l.code()).collect::<Vec<_>>().join("+")
}

/// 한국어 구간에 완성되지 않은 글자(표현용 낱자모 제외)가 섞인 후보인가 (예: gㅐ, ㅗ디).
fn has_broken_hangul(c: &Candidate) -> bool {
    c.segments.iter().any(|s| {
        s.lang == Some(Lang::Ko) && compose(&s.keys).orphan_list.iter().any(|j| !EXPRESSIVE_JAMO.contains(*j))
    })
}

fn seg(text: &str, lang: &str) -> PreeditSegment {
    PreeditSegment { text: text.to_string(), lang: lang.to_string(), ambiguous: false, focused: false }
}

fn fullwidth(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_graphic() { char::from_u32(c as u32 - 0x21 + 0xFF01).unwrap_or(c) } else { c })
        .collect()
}

/// 부분 변환의 한 부분 (언어 구간, 일본어는 Mozc 문절).
#[derive(Clone, Debug)]
struct Part {
    keys: String,
    after_noun: bool,
    choices: Vec<Choice>,
    sel: usize,
    /// 일본어 구간에서 나온 문절이면 그 구간 번호 (`Parts::runs`). Shift+←/→로 같은 구간 안에서 경계를 옮긴다.
    run: Option<usize>,
}

/// 부분 변환 상태: 부분들과 지금 고치는 부분.
#[derive(Clone, Debug)]
struct Parts {
    parts: Vec<Part>,
    focus: usize,
    /// 일본어 구간들의 키 (경계를 학습할 때 쓴다).
    runs: Vec<String>,
    /// Shift+←/→로 경계를 옮겼는가 (확정할 때 그 나눔을 기억한다).
    resized: bool,
}

/// 로마자 키에서 가나 단위로 자를 수 있는 위치 (바이트, 0과 끝 포함). 앞뒤가 모두 가나로 남김없이 바뀌는 곳만.
fn kana_cuts(keys: &str) -> Vec<usize> {
    let mut cuts = vec![0];
    for i in 1..keys.len() {
        if keys.is_char_boundary(i) && parse(&keys[..i]).leftover == 0 && parse(&keys[i..]).leftover == 0 {
            cuts.push(i);
        }
    }
    cuts.push(keys.len());
    cuts
}

/// 후보의 표시 언어 (밑줄·언어 속성용).
fn choice_lang(c: &Choice) -> &'static str {
    match c.group.as_str() {
        "ja" | "en+ja" => "ja",
        "ko" => "ko",
        "en" => "en",
        _ => match c.cand.form.last() {
            Some((l, _)) => l.code(),
            None => "other",
        },
    }
}

/// 로마자 키를 Mozc 문절 읽기에 맞춰 나눈다 (바이트 위치 범위). 맞출 수 없으면 None.
fn split_by_readings(keys: &str, readings: &[String]) -> Option<Vec<(usize, usize)>> {
    if readings.len() < 2 || !keys.is_ascii() {
        return None;
    }
    let n = keys.len();
    let mut out = Vec::new();
    let mut start = 0;
    let mut acc = String::new();
    for (k, r) in readings.iter().enumerate() {
        acc.push_str(r);
        if k == readings.len() - 1 {
            if start >= n {
                return None;
            }
            out.push((start, n));
            break;
        }
        // 이 문절까지의 읽기와 정확히 같은 가나가 되는 가장 긴 앞부분 (nn, っ 등을 다 먹도록)
        let mut best = None;
        for i in start + 1..n {
            let p = parse(&keys[..i]);
            if p.leftover == 0 && p.kana == acc {
                best = Some(i);
            }
        }
        let i = best?;
        out.push((start, i));
        start = i;
    }
    Some(out)
}

/// Tab: 다음(forward) 또는 이전 묶음의 첫 후보 위치.
fn group_jump(list: &[Choice], sel: usize, forward: bool) -> usize {
    let n = list.len();
    if n == 0 {
        return 0;
    }
    let starts: Vec<usize> = (0..n).filter(|&i| i == 0 || list[i].group != list[i - 1].group).collect();
    let cur = starts.iter().rposition(|&st| st <= sel).unwrap_or(0);
    let next = if forward { (cur + 1) % starts.len() } else { (cur + starts.len() - 1) % starts.len() };
    starts[next]
}

/// Shift 탭으로 처음 열 때의 선택: 일본어·기호 묶음이면 다음 후보, 그 밖에는 다음 언어 묶음의 첫 후보.
fn initial_selection(list: &[Choice]) -> usize {
    // 사용자 사전에 등록한 변환이 있으면 그것부터
    if list.first().is_some_and(|c| c.group == DICT) {
        return 0;
    }
    if list.len() < 2 {
        return 0;
    }
    if list[0].group == "ja" || list[0].group == "en+ja" || list[0].cand.form.is_empty() {
        return 1;
    }
    match group_jump(list, 0, true) {
        0 => 1,
        i => i,
    }
}

// ---------------------------------------------------------------- 키

fn is_letter(k: &Key) -> bool {
    (0x41..=0x5A).contains(&k.vk) && !k.ctrl && !k.alt
}

fn is_modifier(vk: u16) -> bool {
    matches!(vk, 0x10..=0x12 | 0x14 | 0x5B | 0x5C | 0xA0..=0xA5)
}

fn digit(k: &Key) -> Option<usize> {
    if !k.ctrl && !k.alt && !k.shift && (0x31..0x31 + PICK_KEYS).contains(&k.vk) {
        Some((k.vk - 0x31) as usize)
    } else {
        None
    }
}

fn is_fullwidth_space(k: &Key) -> bool {
    k.vk == VK_SPACE && k.shift && !k.ctrl && !k.alt
}

fn is_dash(k: &Key) -> bool {
    k.vk == VK_OEM_MINUS && !k.shift && !k.ctrl && !k.alt
}

use ipc::symbol_char;

/// 기호 조합의 후보: (텍스트, 라벨). 첫 번째가 기본 표시.
fn symbol_variants(sym: &str, ja: bool) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut push = |t: String, l: &str| {
        if !t.is_empty() && !out.iter().any(|(x, _)| *x == t) {
            out.push((t, l.to_string()));
        }
    };
    let ja_all: Option<String> = sym.chars().map(ja_punct).collect();
    if ja {
        if let Some(j) = &ja_all {
            push(j.clone(), "ja");
        }
    }
    push(sym.to_string(), "en");
    if let Some(j) = &ja_all {
        push(j.clone(), "ja");
    }
    push(fullwidth(sym), FULLWIDTH);
    let special: &[&str] = match sym {
        "." => &["…", "・", "·"],
        "," => &["、", "，"],
        "!" => &["‼", "¡"],
        "?" => &["⁇", "⁉", "¿"],
        "-" => &["ー", "—", "–", "―", "‐"],
        "~" => &["〜", "～", "≈"],
        "/" => &["・", "÷", "／"],
        "<" => &["〈", "《", "≪", "←", "≤"],
        ">" => &["〉", "》", "≫", "→", "≥"],
        "[" => &["「", "『", "【", "〔"],
        "]" => &["」", "』", "】", "〕"],
        "{" => &["〈"],
        "}" => &["〉"],
        "(" => &["「"],
        ")" => &["」"],
        "*" => &["※", "×", "★", "☆"],
        "\"" => &["“", "”", "「", "」"],
        "'" => &["‘", "’", "『", "』"],
        "^" => &["↑"],
        "+" => &["±"],
        "=" => &["≠", "≒", "≈"],
        "%" => &["‰"],
        "#" => &["♯"],
        "$" => &["￦", "￥", "€", "£"],
        "\\" => &["￦", "￥"],
        "|" => &["│"],
        ":" => &["∵", "∴"],
        "->" => &["→", "⇒"],
        "<-" => &["←", "⇐"],
        "=>" => &["⇒"],
        "<=" => &["≤", "⇐"],
        ">=" => &["≥"],
        "<>" => &["↔", "⇔"],
        "..." => &["…"],
        "!?" => &["⁉"],
        "!!" => &["‼"],
        "--" => &["—", "―"],
        _ => &[],
    };
    for x in special {
        push(x.to_string(), SYMBOL);
    }
    // 한 자리 숫자: 원 숫자, 한자 숫자
    if let [c] = sym.chars().collect::<Vec<_>>()[..] {
        if let Some(d) = c.to_digit(10) {
            push(["⓪", "①", "②", "③", "④", "⑤", "⑥", "⑦", "⑧", "⑨"][d as usize].to_string(), SYMBOL);
            push(["〇", "一", "二", "三", "四", "五", "六", "七", "八", "九"][d as usize].to_string(), "ja");
        }
    }
    out
}

fn symbol_choice(sym: &str, text: String, label: String) -> Choice {
    let cand = Candidate {
        form: Vec::new(),
        segments: vec![engine::detector::Segment { lang: None, keys: sym.to_string(), text: text.clone() }],
        score: 0.0,
    };
    let group = if label == FULLWIDTH || label == SYMBOL { SYM_GROUP.to_string() } else { label.clone() };
    Choice { cand, texts: vec![text], mozc_pick: None, group, label }
}

/// Mozc가 일본어 후보로 주는 로마자 변형 (arigatou, ARIGATOU, Arigatou, ａｒｉｇａｔｏｕ)을 일본어 묶음 대신
/// 영어 / 전각·기호 묶음에 넣는다. 반각 로마자(글자·숫자만) → 영어, 전각 로마자(글자·숫자만) → 전각.
/// 기호가 섞인 것(m(_ _)m 같은 얼굴 문자)은 일본어로 둔다.
/// None: 로마자 변형이 아님 (일본어 후보로 둔다). Some(None): 친 철자와 다른 로마자라 뺀다. Some(Some(c)): 옮길 후보.
fn latin_variant(keys: &str, text: &str) -> Option<Option<Choice>> {
    let half = !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric()) && text.chars().any(|c| c.is_ascii_alphabetic());
    let full = !text.is_empty()
        && text.chars().all(|c| matches!(c, '\u{FF10}'..='\u{FF19}' | '\u{FF21}'..='\u{FF3A}' | '\u{FF41}'..='\u{FF5A}'))
        && text.chars().any(|c| !matches!(c, '\u{FF10}'..='\u{FF19}'));
    if !half && !full {
        return None;
    }
    // 친 철자와 같은 것만 (대소문자·전각만 다른 것). tukue에 Mozc가 주는 tsukue 같은 다른 철자는 뺀다.
    let ascii: String = text
        .chars()
        .map(|c| if ('\u{FF01}'..='\u{FF5E}').contains(&c) { char::from_u32(c as u32 - 0xFEE0).unwrap_or(c) } else { c })
        .collect();
    if ascii.to_lowercase() != keys.to_lowercase() {
        return Some(None);
    }
    let cand = Candidate {
        form: vec![(Lang::En, keys.chars().count())],
        segments: vec![engine::detector::Segment { lang: Some(Lang::En), keys: keys.to_string(), text: text.to_string() }],
        score: 0.0,
    };
    let (label, group) = if half { ("en", "en") } else { (FULLWIDTH, SYM_GROUP) };
    Some(Some(Choice { cand, texts: vec![text.to_string()], mozc_pick: None, label: label.into(), group: group.into() }))
}

/// 같은 묶음끼리 모은다 (처음 나온 순서대로, 기호·전각 묶음은 맨 뒤). 첫 후보는 그대로 맨 앞에 둔다.
fn regroup(list: Vec<Choice>) -> Vec<Choice> {
    let mut order: Vec<String> = Vec::new();
    for c in &list {
        if c.group != SYM_GROUP && !order.contains(&c.group) {
            order.push(c.group.clone());
        }
    }
    order.push(SYM_GROUP.to_string());
    let first = list.first().map(|c| c.group.clone());
    if let Some(f) = &first {
        // 첫 후보(기본 표시)의 묶음을 맨 앞에
        if let Some(i) = order.iter().position(|g| g == f) {
            let g = order.remove(i);
            order.insert(0, g);
        }
    }
    let mut out = Vec::with_capacity(list.len());
    for g in &order {
        out.extend(list.iter().filter(|c| &c.group == g).cloned());
    }
    out
}

/// 사용자 사전 후보. 언어(문맥용)는 변환 글자로 정한다. 구간 언어는 비워 두어 Mozc 확정·학습을 거치지 않는다.
fn dict_choice(keys: &str, text: String) -> Choice {
    let lang = if text.chars().any(|c| matches!(c, '\u{3040}'..='\u{30FF}' | '\u{4E00}'..='\u{9FFF}')) {
        Lang::Ja
    } else if text.chars().any(|c| matches!(c, '\u{AC00}'..='\u{D7A3}' | '\u{3131}'..='\u{318E}')) {
        Lang::Ko
    } else {
        Lang::En
    };
    let cand = Candidate {
        form: vec![(lang, keys.chars().count())],
        segments: vec![engine::detector::Segment { lang: None, keys: keys.to_string(), text: text.clone() }],
        score: 0.0,
    };
    Choice { cand, texts: vec![text], mozc_pick: None, label: DICT.into(), group: DICT.into() }
}

/// 일본어 문맥에서 바꿔 넣는 기호.
fn ja_punct(c: char) -> Option<char> {
    Some(match c {
        '.' => '。',
        ',' => '、',
        '[' => '「',
        ']' => '」',
        '/' => '・',
        '?' => '？',
        '!' => '！',
        _ => return None,
    })
}

// ---------------------------------------------------------------- 세션

pub struct Session<'m> {
    det: Detector<'m>,
    keys: String,                       // 아직 확정하지 않은 친 키 그대로
    sym: String,                        // 조합 중인 기호·숫자 (keys와 동시에 쓰지 않는다)
    parts: Option<Parts>,               // 부분 변환 중 (긴 입력을 나눠 부분마다 후보를 고른다)
    /// 이어서 변환(continue) 중 Space를 친 위치 (keys 안의 글자 위치)
    ja_breaks: Vec<usize>,
    /// 시험용: 설정 파일 대신 쓸 일본어 Space 동작
    ja_space_override: Option<crate::settings::JaSpace>,
    raw: bool,                          // 친 키 그대로 보기 중
    prev: Option<Lang>,                 // 직전에 확정한 언어 (문맥)
    run: usize,                         // 같은 언어로 이어서 확정한 단어 수 (언어 가중치)
    open: Option<(Vec<Choice>, usize)>, // 후보창: 후보 목록과 선택 위치
    pinned: Option<Choice>,             // 숫자로 고른 후보 (확정 전까지 표시)
    history: SharedHistory,
    history_path: Option<PathBuf>,
    mozc: MozcBridge,
    /// false면 확정을 학습하지 않는다 (판정 기록·한자·Mozc). 샌드박스(AppContainer)·낮은 무결성 연결.
    learn: bool,
    /// 이 연결의 프로그램 실행 파일 이름 (Hello)
    pub app: String,
    /// 앞 문맥으로 쓸, 바로 전에 확정한 일본어와 그 시각 (CONTEXT_TTL이 지나거나 다른 언어를 확정하면 버린다)
    ja_context: Option<(String, Instant)>,
}

/// 앞 문맥을 쓰는 시간. 입력칸을 옮긴 것을 백엔드가 늘 알지는 못하므로, 잠깐 쉬면 버린다.
const CONTEXT_TTL: Duration = Duration::from_secs(20);
/// 앞 문맥으로 넘기는 최대 글자 수.
const CONTEXT_CHARS: usize = 20;

impl<'m> Session<'m> {
    pub fn new(models: &'m Models, history: SharedHistory, history_path: Option<PathBuf>, mozc_server: Option<PathBuf>) -> Self {
        let mut det = Detector::new(models, vec![Lang::En, Lang::Ko, Lang::Ja]);
        det.history = Some(history.clone());
        det.dash_in_tokens = true;
        Self {
            det,
            keys: String::new(),
            sym: String::new(),
            parts: None,
            ja_space_override: None,
            ja_breaks: Vec::new(),
            raw: false,
            prev: None,
            run: 0,
            open: None,
            pinned: None,
            history,
            history_path,
            mozc: MozcBridge::new(mozc_server),
            learn: true,
            app: String::new(),
            ja_context: None,
        }
    }

    /// 확정한 결과로 앞 문맥을 고친다: 일본어로 끝나면 이어 붙여 기억, 아니면 버린다.
    fn note_commit_context(&mut self, text: &str, segs: &[PreeditSegment]) {
        let ends_ja = segs.iter().rev().find(|s| !s.text.trim().is_empty()).is_some_and(|s| s.lang == "ja");
        if ends_ja {
            let prev = self.ja_context.take().filter(|(_, t)| t.elapsed() < CONTEXT_TTL).map(|(s, _)| s).unwrap_or_default();
            let joined = format!("{prev}{text}");
            let tail: String = joined.chars().rev().take(CONTEXT_CHARS).collect::<Vec<_>>().into_iter().rev().collect();
            self.ja_context = Some((tail.clone(), Instant::now()));
            self.mozc.set_context(Some(tail));
        } else {
            self.ja_context = None;
            self.mozc.set_context(None);
        }
    }

    /// 오래된 앞 문맥을 버린다 (키를 받을 때마다).
    fn expire_context(&mut self) {
        if self.ja_context.as_ref().is_some_and(|(_, t)| t.elapsed() >= CONTEXT_TTL) {
            self.ja_context = None;
            self.mozc.set_context(None);
        }
    }

    /// 이 연결의 확정을 학습할지 (샌드박스 앱이 가짜 입력으로 공용 학습을 바꾸지 못하게, 보안 검토 2026-11-24 R2).
    pub fn set_learning(&mut self, on: bool) {
        self.learn = on;
        self.mozc.learn = on;
    }

    /// 설정을 반영한다 (요청마다): 사용할 언어. 조합 중에는 바꾸지 않는다.
    pub fn apply_settings(&mut self, s: &crate::settings::Settings) {
        if self.composing() {
            return;
        }
        let mut langs = vec![Lang::En];
        if s.languages.ko {
            langs.push(Lang::Ko);
        }
        if s.languages.ja {
            langs.push(Lang::Ja);
        }
        // 언어 고정: 한국어·일본어는 그 언어로만 판정 (English 고정은 키를 받지 않는다: main)
        match crate::lock::get() {
            Some(l @ (Lang::Ko | Lang::Ja)) => langs = vec![l],
            _ => {}
        }
        if self.det.langs != langs {
            crate::log(&format!("languages: {langs:?}"));
            self.det.langs = langs;
            if self.prev.is_some_and(|l| !self.det.langs.contains(&l)) {
                self.prev = None;
                self.run = 0;
            }
        }
    }

    /// 조합 중인가 (외부에서 English 고정 판단용).
    pub fn is_composing(&self) -> bool {
        self.composing()
    }

    /// 한/영 키: 지금 조합을 확정하고 언어 고정을 다음 상태로 바꾼다.
    pub fn cycle_lock(&mut self, s: &crate::settings::Settings) -> Response {
        let mut r = self.flush();
        let quick = crate::lock::note_press();
        let next = crate::lock::press(crate::lock::get(), quick, s.languages.ko, s.languages.ja);
        crate::lock::set(next);
        self.apply_settings(s);
        r.eaten = true;
        r
    }

    /// 입력 표시기: 고정이면 그 언어, 아니면 조합 중인 마지막 구간의 언어, 없으면 직전에 확정한 언어.
    pub fn indicator(&self, resp: &Response) -> ipc::Indicator {
        if let Some(l) = crate::lock::get() {
            return ipc::Indicator { lang: l.code().into(), locked: true };
        }
        let composing = resp.preedit.iter().rev().map(|p| p.lang.as_str()).find(|l| matches!(*l, "ko" | "en" | "ja"));
        let lang = composing.map(str::to_string).or_else(|| self.prev.map(|l| l.code().to_string())).unwrap_or_else(|| "ko".into());
        ipc::Indicator { lang, locked: false }
    }

    /// 이 프로그램에서 IME를 끈 상태인가 (조합 중이면 끝까지 받는다).
    pub fn app_off(&self, s: &crate::settings::Settings) -> bool {
        !self.composing() && s.app_disabled(&self.app)
    }

    /// 학습 기록을 모두 지운다: 판정 기록(history.json), 한자 선택, Mozc 사용자 학습.
    pub fn clear_learning(&mut self) -> Response {
        self.clear();
        if let Ok(mut h) = self.history.lock() {
            *h = engine::detector::History::default();
            if let Some(p) = &self.history_path {
                let _ = h.save(p);
            }
        }
        crate::hanja::clear_learning();
        crate::boundary::clear();
        crate::applangs::clear();
        self.mozc.clear_learning();
        crate::log("learning cleared");
        Response::default()
    }

    fn composing(&self) -> bool {
        !self.keys.is_empty() || !self.sym.is_empty()
    }

    /// 이어서 변환 중 마지막 Space 뒤의 키가 (2키 이상) 일본어가 아닌 것으로 판정되면,
    /// 그 앞(일본어)을 확정하고 뒤만 조합으로 남긴다. 확정 응답을 돌려준다.
    fn split_off_non_ja(&mut self) -> Option<Response> {
        let &b = self.ja_breaks.last()?;
        let suffix = self.keys.get(b..)?.to_string();
        // 로마자로 가나가 되지 않는 글자가 2개 이상일 때만 (일본어 단어의 앞부분은 대개 가나로 풀린다: ga, gak)
        if suffix.chars().count() < 2 || parse(&suffix).leftover < 2 {
            return None;
        }
        let dec = self.det.decide(&suffix, Some(Lang::Ja));
        if dec.tokens.first().is_none_or(|t| t.chosen.start() == Lang::Ja) {
            return None;
        }
        self.keys.truncate(b);
        let c = self.commit("");
        self.keys = suffix;
        Some(c)
    }

    fn ja_space(&self) -> crate::settings::JaSpace {
        self.ja_space_override.unwrap_or_else(|| crate::settings::current().ja_space)
    }


    /// 지금 일본어 문맥인가: 조합 중이면 표시 중인 후보의 마지막 구간, 아니면 직전에 확정한 언어.
    /// '-'를 장음(ー)으로 조합에 넣을까: 일본어 문맥이거나, 일본어를 쓰는 중이고 지금 단어가 가나로 온전히 읽힐 때.
    /// 앞 단어가 영어로 판정돼도(예: me → me) 장음을 칠 수 있게 한다 (me-ru → めーる). 판정은 '-'까지 넣은 키로 다시 한다.
    fn dash_as_long_vowel(&self) -> bool {
        if self.keys.is_empty() {
            return false;
        }
        if self.ja_context() {
            return true;
        }
        if self.raw || !self.sym.is_empty() || self.parts.is_some() || !self.det.langs.contains(&Lang::Ja) {
            return false;
        }
        let word = self.keys.rsplit(|c: char| !c.is_ascii_alphabetic() && c != '-').next().unwrap_or("");
        word.ends_with(|c: char| c.is_ascii_alphabetic()) && parse(word).leftover == 0
    }

    fn ja_context(&self) -> bool {
        if let Some(ps) = &self.parts {
            return ps.parts.last().is_some_and(|p| choice_lang(&p.choices[p.sel]) == "ja");
        }
        if !self.sym.is_empty() {
            let c = self.open.as_ref().and_then(|(l, i)| l.get(*i)).or(self.pinned.as_ref());
            // 일본어 기호(。、？ 등)·전각을 골랐거나, 직전 단어가 일본어면 일본어 문맥
            return c.is_some_and(|c| c.label == "ja" || c.label == FULLWIDTH) || self.prev == Some(Lang::Ja);
        }
        if self.composing() {
            if self.raw {
                return false;
            }
            if let Some((list, sel)) = &self.open {
                return list.get(*sel).is_some_and(|c| c.cand.end() == Lang::Ja && c.label != FULLWIDTH);
            }
            if let Some(c) = &self.pinned {
                return c.cand.end() == Lang::Ja && c.label != FULLWIDTH;
            }
            let dec = self.det.decide(&self.keys, self.prev);
            return dec.tokens.last().is_some_and(|t| t.chosen.end() == Lang::Ja);
        }
        self.prev == Some(Lang::Ja)
    }

    pub fn test(&self, k: &Key) -> Response {
        let eat = Response { eaten: true, ..Default::default() };
        if is_letter(k) {
            return eat;
        }
        if is_dash(k) && self.dash_as_long_vowel() {
            return eat; // 장음 ー
        }
        if let (Some(d), Some((list, sel))) = (digit(k), &self.open) {
            if page_start(*sel) + d < list.len() {
                return eat; // 후보 고르기
            }
        }
        if let (Some(d), Some(ps)) = (digit(k), &self.parts) {
            let p = &ps.parts[ps.focus];
            if page_start(p.sel) + d < p.choices.len() {
                return eat;
            }
        }
        if symbol_char(k).is_some() {
            return eat; // 기호·숫자도 조합에 넣는다 (Shift 탭으로 변형)
        }
        if is_fullwidth_space(k) {
            return eat; // Shift+Space: 전각 공백
        }
        if !self.composing() || is_modifier(k.vk) {
            return Response::default();
        }
        // 후보창이 열려 있으면 방향키·Tab으로 후보를 옮긴다 (없으면 아래에서 먼저 확정하고 앱에 넘긴다)
        if (self.open.is_some() || self.parts.is_some()) && (matches!(k.vk, VK_PRIOR..=VK_DOWN) || k.vk == VK_TAB) && !k.ctrl && !k.alt {
            return eat;
        }
        // Ctrl+Delete: 후보창에서 고른 후보를 숨긴다
        if self.open.is_some() && k.vk == VK_DELETE && k.ctrl && !k.alt {
            return eat;
        }
        match k.vk {
            VK_BACK | VK_SPACE | VK_RETURN | VK_ESCAPE => eat,
            _ => Response { flush_first: true, ..Default::default() },
        }
    }

    pub fn key(&mut self, k: &Key) -> Response {
        self.expire_context();
        self.det.prior = crate::applangs::prior(&self.app);
        // 부분 변환 중 Shift+←/→: 일본어 문절의 경계를 옮긴다 (일본어 문절이 아니면 그냥 포커스 이동)
        if self.parts.is_some() && k.shift && !k.ctrl && !k.alt && (k.vk == VK_LEFT || k.vk == VK_RIGHT) && self.resize_part(k.vk == VK_RIGHT) {
            return self.respond();
        }
        if let Some(ps) = &mut self.parts {
            if !k.ctrl && !k.alt {
                let last = ps.parts.len() - 1;
                let part = &mut ps.parts[ps.focus];
                let n = part.choices.len().max(1);
                match k.vk {
                    VK_LEFT => {
                        ps.focus = ps.focus.saturating_sub(1);
                        return self.respond();
                    }
                    VK_RIGHT => {
                        ps.focus = (ps.focus + 1).min(last);
                        return self.respond();
                    }
                    VK_DOWN => {
                        part.sel = (part.sel + 1) % n;
                        return self.respond();
                    }
                    VK_UP => {
                        part.sel = (part.sel + n - 1) % n;
                        return self.respond();
                    }
                    VK_TAB => {
                        part.sel = group_jump(&part.choices, part.sel, !k.shift);
                        return self.respond();
                    }
                    VK_NEXT | VK_PRIOR => {
                        part.sel = page_move(part.sel, part.choices.len(), k.vk == VK_NEXT);
                        return self.respond();
                    }
                    VK_BACK => {
                        // 부분 변환을 닫고 친 키 그대로
                        self.parts = None;
                        self.raw = true;
                        return self.respond();
                    }
                    VK_ESCAPE => {
                        self.parts = None;
                        return self.respond();
                    }
                    _ => {
                        if let Some(d) = digit(k) {
                            let i = page_start(part.sel) + d;
                            if i < part.choices.len() {
                                part.sel = i;
                                return self.respond();
                            }
                        }
                    }
                }
            }
        }
        if is_letter(k) {
            let c = (k.vk as u8) as char;
            let ch = if k.shift ^ k.caps { c } else { c.to_ascii_lowercase() };
            // 후보창이 열린 채 글자를 치면 고른 후보로 확정하고 새 조합을 시작한다
            let committed = if self.open.is_some() || self.parts.is_some() || !self.sym.is_empty() { Some(self.commit("")) } else { None };
            self.pinned = None;
            self.keys.push(ch);
            // 이어서 변환 중: Space 뒤 새 단어가 일본어가 아니면 앞의 일본어를 먼저 확정하고 새 단어만 남긴다
            let committed = committed.or_else(|| self.split_off_non_ja());
            let mut r = self.respond();
            if let Some(c) = committed {
                r.commit = c.commit;
                r.commit_segments = c.commit_segments;
            }
            return r;
        }
        if is_dash(k) && self.dash_as_long_vowel() {
            self.open = None;
            self.pinned = None;
            self.keys.push('-');
            return self.respond();
        }
        if let Some(d) = digit(k) {
            if let Some((list, sel)) = &self.open {
                if let Some(c) = list.get(page_start(*sel) + d) {
                    self.pinned = Some(c.clone());
                    self.open = None;
                    return self.respond();
                }
            }
        }
        if is_fullwidth_space(k) {
            // Shift+Space: 조합이 있으면 확정하고 전각 공백(U+3000)을 붙인다
            let mut r = if self.composing() { self.commit("") } else { Response { eaten: true, ..Default::default() } };
            let mut text = r.commit.take().unwrap_or_default();
            text.push('\u{3000}');
            r.commit = Some(text);
            r.commit_segments.push(seg("\u{3000}", "ja"));
            return r;
        }
        if let Some(ch) = symbol_char(k) {
            // 글자 조합, 또는 후보를 고른 기호 조합은 먼저 확정하고 기호 조합을 시작/이어 간다
            let committed = if !self.keys.is_empty() || self.open.is_some() || self.pinned.is_some() || self.parts.is_some() {
                Some(self.commit(""))
            } else {
                None
            };
            self.sym.push(ch);
            let mut r = self.respond();
            if let Some(c) = committed {
                r.commit = c.commit;
                r.commit_segments = c.commit_segments;
            }
            return r;
        }
        if !self.composing() {
            return Response::default();
        }
        if let Some((list, sel)) = &mut self.open {
            if !k.ctrl && !k.alt {
                let n = list.len().max(1);
                match k.vk {
                    VK_DOWN | VK_RIGHT => {
                        *sel = (*sel + 1) % n;
                        return self.respond();
                    }
                    VK_UP | VK_LEFT => {
                        *sel = (*sel + n - 1) % n;
                        return self.respond();
                    }
                    VK_NEXT | VK_PRIOR => {
                        *sel = page_move(*sel, list.len(), k.vk == VK_NEXT);
                        return self.respond();
                    }
                    VK_TAB => {
                        // 다음(Shift+Tab: 이전) 언어 묶음의 첫 후보로
                        *sel = group_jump(list, *sel, !k.shift);
                        return self.respond();
                    }
                    _ => {}
                }
            }
        }
        match k.vk {
            VK_BACK => {
                // 후보창이 있으면: 창을 닫고 친 키 그대로(로마자)로 보인다
                // 후보창이 없으면: 직전에 친 키 하나를 지운다 (조합이 없을 때는 test에서 먹지 않아 앱이 글자를 지움)
                if self.open.is_some() {
                    self.open = None;
                    self.pinned = None;
                    self.raw = true;
                } else if !self.sym.is_empty() {
                    self.pinned = None;
                    self.sym.pop();
                } else {
                    self.pinned = None;
                    self.keys.pop();
                    while self.ja_breaks.last().is_some_and(|&b| b >= self.keys.len()) {
                        self.ja_breaks.pop();
                    }
                    if self.keys.is_empty() {
                        self.raw = false;
                    }
                }
                self.respond()
            }
            VK_SPACE => {
                if self.ja_context() {
                    // 이어서 변환 설정: 글자 조합 중이면 확정하지 않고 이어 간다 (문장을 한 번에 변환)
                    let plain = self.open.is_none() && self.parts.is_none() && self.pinned.is_none() && self.sym.is_empty();
                    if plain && !self.keys.is_empty() && self.ja_space() == crate::settings::JaSpace::Continue {
                        if self.ja_breaks.last() != Some(&self.keys.len()) {
                            self.ja_breaks.push(self.keys.len());
                        }
                        return self.respond();
                    }
                    // 기본: 확정 + 전각 공백
                    return self.commit("\u{3000}");
                }
                self.commit(" ")
            }
            VK_RETURN if k.ctrl && !k.alt => {
                // Ctrl+Enter: 후보창에서 고른 후보를 사전 맨 앞에 넣고 확정
                self.add_pick_to_dict();
                self.commit("")
            }
            VK_DELETE if k.ctrl && !k.alt && self.open.is_some() => self.hide_pick(),
            VK_RETURN => self.commit(""),
            VK_ESCAPE => {
                if self.open.is_some() || self.pinned.is_some() {
                    self.open = None;
                    self.pinned = None;
                } else if self.raw {
                    self.clear();
                } else {
                    self.raw = true;
                }
                self.respond()
            }
            _ => Response::default(),
        }
    }

    /// Ctrl+Enter: 후보창(또는 숫자로 고른) 후보를 "지금 친 키 → 그 글자"로 사전 맨 앞에 넣는다.
    /// 글자 조합일 때만 (기호 조합·부분 변환은 그냥 확정). 샌드박스·낮은 무결성 연결은 넣지 않는다.
    fn add_pick_to_dict(&mut self) {
        if !self.learn || self.keys.is_empty() || !self.sym.is_empty() || self.parts.is_some() {
            return;
        }
        if self.open.is_none() && self.pinned.is_none() {
            return;
        }
        let Some((c, _, _)) = self.current() else { return };
        let text = c.text();
        if crate::userdict::add(&self.keys, &text) {
            crate::log("user_dict: added from candidate window");
        }
    }

    /// Ctrl+Delete: 고른 후보를 이 키의 후보창에서 숨긴다 (사전 후보면 사전에서 뺀다). 창은 열어 둔다.
    fn hide_pick(&mut self) -> Response {
        if !self.learn || self.keys.is_empty() || !self.sym.is_empty() {
            return self.respond();
        }
        let Some((list, sel)) = self.open.take() else { return self.respond() };
        let Some(c) = list.get(sel).cloned() else {
            self.open = Some((list, sel));
            return self.respond();
        };
        if list.len() < 2 {
            // 마지막 하나는 숨기지 않는다
            self.open = Some((list, sel));
            return self.respond();
        }
        let text = c.text();
        let done = if c.group == DICT { crate::userdict::remove(&self.keys, &text) } else { crate::userdict::hide(&self.keys, &text) };
        let mut list = list;
        if done {
            list.remove(sel);
        }
        let sel = sel.min(list.len() - 1);
        self.open = Some((list, sel));
        self.respond()
    }

    /// 왼쪽 Shift 탭: 후보창을 열거나 다음 후보로.
    pub fn shift_tap(&mut self) -> Response {
        if !self.composing() {
            return Response::default();
        }
        // 부분 변환 중: 지금 부분의 다음 후보
        if let Some(ps) = &mut self.parts {
            let part = &mut ps.parts[ps.focus];
            part.sel = (part.sel + 1) % part.choices.len().max(1);
            return self.respond();
        }
        // 여러 부분으로 나뉘는 입력이면 부분 변환을 시작한다
        if self.open.is_none() && self.sym.is_empty() {
            self.raw = false;
            if let Some(ps) = self.build_parts() {
                self.pinned = None;
                self.parts = Some(ps);
                return self.respond();
            }
        }
        match &mut self.open {
            Some((list, sel)) => *sel = (*sel + 1) % list.len().max(1),
            None => {
                let list = self.candidate_list();
                if list.is_empty() {
                    return self.respond();
                }
                let mut sel = initial_selection(&list);
                if list[0].group == "ja" {
                    // 일본어: 맨 앞(가나)부터, 지금 보이는 것과 같으면 다음
                    let shown = self.current().map(|x| x.0.text()).unwrap_or_default();
                    sel = list.iter().position(|c| c.text() != shown).unwrap_or(0);
                }
                self.raw = false;
                self.pinned = None;
                self.open = Some((list, sel));
            }
        }
        self.respond()
    }

    pub fn flush(&mut self) -> Response {
        if self.composing() { self.commit("") } else { Response::default() }
    }

    pub fn reset(&mut self) -> Response {
        self.clear();
        // 입력칸이 바뀌었거나 앱이 조합을 끊었다: 앞 문맥도 버린다
        self.ja_context = None;
        self.mozc.set_context(None);
        Response::default()
    }

    fn clear(&mut self) {
        self.keys.clear();
        self.ja_breaks.clear();
        self.sym.clear();
        self.parts = None;
        self.raw = false;
        self.open = None;
        self.pinned = None;
    }

    /// 판정 후보의 구간별 표시 텍스트. 일본어는 가나가 완성되면 Mozc 변환 결과.
    fn display_texts(&mut self, c: &Candidate) -> Vec<String> {
        c.segments
            .iter()
            .enumerate()
            .map(|(i, s)| {
                if s.lang == Some(Lang::Ja) {
                    let p = parse(&s.keys);
                    let after_noun = i > 0 && c.segments[i - 1].lang == Some(Lang::En);
                    if p.leftover == 0 {
                        if let Some(conv) = self.mozc.conversion_ctx(&p.kana, &s.keys, after_noun) {
                            return conv.text();
                        }
                    }
                    p.kana
                } else {
                    s.text.clone()
                }
            })
            .collect()
    }

    fn choice(&mut self, c: &Candidate) -> Choice {
        let group = if c.form.len() == 1 { c.start().code().to_string() } else { "mix".to_string() };
        Choice { texts: self.display_texts(c), cand: c.clone(), mozc_pick: None, label: label(c), group }
    }

    /// 현재 입력의 후보. 문맥과 상관없이 언어마다 묶음을 만든다 (1위 언어 묶음 먼저):
    /// 영어 = 그대로 + 전각, 한국어 = 한글 + 한자, 일본어 = Mozc 후보. 그 뒤 섞인 형태, 깨진 한글.
    fn candidate_list(&mut self) -> Vec<Choice> {
        if !self.sym.is_empty() {
            let sym = self.sym.clone();
            return regroup(
                symbol_variants(&sym, self.prev == Some(Lang::Ja))
                    .into_iter()
                    .map(|(t, l)| symbol_choice(&sym, t, l))
                    .collect(),
            );
        }
        let keys = self.keys.clone();
        self.candidate_list_for(&keys, false)
    }

    /// 키 문자열 하나의 후보 (언어 묶음). after_noun_ja: 영단어 뒤 일본어 구간 (Mozc에 これ를 붙여 변환).
    fn candidate_list_for(&mut self, keys: &str, after_noun_ja: bool) -> Vec<Choice> {
        let dec = self.det.decide(keys, self.prev);
        let Some(t) = dec.tokens.first().cloned() else { return Vec::new() };
        let mut out: Vec<Choice> = Vec::new();
        fn add(out: &mut Vec<Choice>, ch: Choice) {
            if out.len() < MAX_CANDIDATES && !out.iter().any(|o| o.text() == ch.text()) {
                out.push(ch);
            }
        }

        // 영단어 + 일본어로 판정됐으면 그 Mozc 후보 묶음을 먼저
        // 사용자 사전 (키 전체가 등록된 것)
        for text in crate::userdict::lookup(keys) {
            add(&mut out, dict_choice(keys, text));
        }
        let segs = t.chosen.segments.clone();
        if let [(Lang::En, _), (Lang::Ja, _)] = t.chosen.form.as_slice() {
            let p = parse(&segs[1].keys);
            if p.leftover == 0 {
                if let Some(conv) = self.mozc.conversion_ctx(&p.kana, &segs[1].keys, true) {
                    let rest: String = conv.segments.iter().skip(1).cloned().collect();
                    for (id, v) in conv.candidates.iter().take(MAX_JA) {
                        let texts = vec![segs[0].text.clone(), format!("{v}{rest}")];
                        let ch = Choice { cand: t.chosen.clone(), texts, mozc_pick: Some(*id), label: "en+ja".into(), group: "en+ja".into() };
                        add(&mut out, ch);
                    }
                }
            }
        }
        // 한 언어 후보: 순위대로, 언어마다 한 번
        let all: Vec<Candidate> = std::iter::once(t.chosen.clone()).chain(t.ranked.iter().cloned()).collect();
        let mut seen_langs: Vec<Lang> = Vec::new();
        let mut broken: Vec<Choice> = Vec::new();
        for c in all.iter().filter(|c| c.form.len() == 1) {
            let lang = c.start();
            if seen_langs.contains(&lang) {
                continue;
            }
            seen_langs.push(lang);
            match lang {
                Lang::Ja => {
                    let keys = c.segments[0].keys.clone();
                    let p = parse(&keys);
                    let mut any = false;
                    if p.leftover == 0 {
                        let conv = self.mozc.conversion_ctx(&p.kana, &keys, after_noun_ja);
                        // 가나 후보를 일본어 묶음 맨 앞에: 히라가나, 가타카나, 반각 가타카나 (Mozc가 아직 없어도).
                        // 한 문절이고 Mozc 후보에 같은 글자가 있으면 그 id로 확정(학습), 없으면 Mozc를 거치지 않는다.
                        let kata = to_katakana(&p.kana);
                        for (text, label) in [(p.kana.clone(), HIRAGANA), (kata.clone(), KATAKANA), (to_halfwidth_katakana(&kata), HALF_KANA)] {
                            let pick = conv
                                .as_ref()
                                .filter(|cv| cv.segments.len() == 1)
                                .and_then(|cv| cv.candidates.iter().find(|(_, v)| *v == text).map(|(id, _)| *id));
                            let ch = Choice { cand: c.clone(), texts: vec![text], mozc_pick: pick, label: label.into(), group: "ja".into() };
                            add(&mut out, ch);
                            any = true;
                        }
                        // 발음대로 친 장음 (koohii): ー로 바꾼 가타카나와 그 읽기의 Mozc 후보 몇 개 (コーヒー, 珈琲)
                        if let Some(lk) = long_vowel_keys(&keys) {
                            let lp = parse(&lk);
                            if lp.leftover == 0 {
                                let mut lc = c.clone();
                                lc.segments[0].keys = lk.clone();
                                lc.segments[0].text = lp.kana.clone();
                                let lconv = self.mozc.conversion_ctx(&lp.kana, &lk, after_noun_ja);
                                let kata = to_katakana(&lp.kana);
                                let pick = lconv
                                    .as_ref()
                                    .filter(|cv| cv.segments.len() == 1)
                                    .and_then(|cv| cv.candidates.iter().find(|(_, v)| *v == kata).map(|(id, _)| *id));
                                add(&mut out, Choice { cand: lc.clone(), texts: vec![kata], mozc_pick: pick, label: KATAKANA.into(), group: "ja".into() });
                                if let Some(lconv) = lconv {
                                    let rest: String = lconv.segments.iter().skip(1).cloned().collect();
                                    for (id, v) in lconv.candidates.iter().take(MAX_LONG_JA) {
                                        let ch = Choice { cand: lc.clone(), texts: vec![format!("{v}{rest}")], mozc_pick: Some(*id), label: "ja".into(), group: "ja".into() };
                                        add(&mut out, ch);
                                    }
                                }
                            }
                        }
                        if let Some(conv) = conv {
                            let rest: String = conv.segments.iter().skip(1).cloned().collect();
                            for (id, v) in conv.candidates.iter().take(MAX_JA) {
                                any = true;
                                let text = format!("{v}{rest}");
                                if let Some(moved) = latin_variant(&keys, &text) {
                                    if let Some(ch) = moved {
                                        add(&mut out, ch);
                                    }
                                    continue;
                                }
                                let ch = Choice { cand: c.clone(), texts: vec![text], mozc_pick: Some(*id), label: "ja".into(), group: "ja".into() };
                                add(&mut out, ch);
                            }
                        }
                    }
                    if !any {
                        let ch = self.choice(c);
                        add(&mut out, ch);
                    }
                }
                Lang::Ko => {
                    let ch = self.choice(c);
                    if has_broken_hangul(c) {
                        broken.push(ch);
                        continue;
                    }
                    add(&mut out, ch);
                    for h in crate::hanja::candidates(&c.segments[0].text, MAX_HANJA) {
                        let ch = Choice { cand: c.clone(), texts: vec![h], mozc_pick: None, label: HANJA.into(), group: "ko".into() };
                        add(&mut out, ch);
                    }
                }
                Lang::En => {
                    let ch = self.choice(c);
                    let fw = fullwidth(&c.segments[0].keys);
                    add(&mut out, ch.clone());
                    add(&mut out, Choice { texts: vec![fw], label: FULLWIDTH.into(), group: SYM_GROUP.into(), ..ch });
                }
            }
        }
        // 친 그대로(로마자): 판정 순위에 영어가 없어도 언제나 고를 수 있게
        if !seen_langs.contains(&Lang::En) && !keys.is_empty() {
            let raw = Candidate {
                form: vec![(Lang::En, keys.chars().count())],
                segments: vec![engine::detector::Segment { lang: Some(Lang::En), keys: keys.to_string(), text: keys.to_string() }],
                score: 0.0,
            };
            let ch = Choice { texts: vec![keys.to_string()], cand: raw, mozc_pick: None, label: "en".into(), group: "en".into() };
            add(&mut out, ch.clone());
            add(&mut out, Choice { texts: vec![fullwidth(keys)], label: FULLWIDTH.into(), group: SYM_GROUP.into(), ..ch });
        }
        // 여러 언어가 섞인 후보: 모든 구간이 칠 법한 것만 (ariga새ㅕ, dkㄴ녕 같은 조합은 뺀다).
        // 자동 판정이 고른 형태는 언제나 남긴다 (지금 보이는 것을 후보창에서 다시 고를 수 있게).
        let mut mixed = 0;
        for c in all.iter().filter(|c| c.form.len() > 1) {
            if mixed >= 3 {
                break;
            }
            let plausible = c.segments.iter().all(|s| s.lang.is_none_or(|l| self.det.segment_plausible(l, &s.keys)));
            if !plausible && c.form != t.chosen.form {
                continue;
            }
            mixed += 1;
            let ch = self.choice(c);
            add(&mut out, ch);
        }
        // 깨진 한글 한 언어 후보는 판정이 그것을 골랐을 때만
        for ch in broken.into_iter().filter(|ch| ch.cand.form == t.chosen.form) {
            add(&mut out, Choice { group: "mix".into(), ..ch });
        }
        // Ctrl+Delete로 숨긴 후보는 빼되, 하나도 남지 않게 하지는 않는다 (사전 후보는 사전에서 따로 뺀다)
        let hidden = crate::userdict::hidden(keys);
        if !hidden.is_empty() {
            let kept: Vec<Choice> = out.iter().filter(|c| c.group == DICT || !hidden.contains(&c.text())).cloned().collect();
            if !kept.is_empty() {
                out = kept;
            }
        }
        regroup(out)
    }

    /// 지금 표시 중인 결과를 부분으로 나눈다: 언어 구간마다, 일본어는 Mozc 문절마다. 두 부분 이상일 때만.
    fn build_parts(&mut self) -> Option<Parts> {
        let (c, _, _) = self.current()?;
        if c.cand.form.is_empty() {
            return None;
        }
        // (키, 지금 보이는 텍스트(None이면 일본어 첫 변환), 영단어 뒤 일본어인가, 일본어 구간 번호)
        let mut specs: Vec<(String, Option<String>, bool, Option<usize>)> = Vec::new();
        let mut runs: Vec<String> = Vec::new();
        for (i, (s, shown)) in c.cand.segments.iter().zip(c.texts.iter()).enumerate() {
            let after = i > 0 && c.cand.segments[i - 1].lang == Some(Lang::En) && s.lang == Some(Lang::Ja);
            if s.lang == Some(Lang::Ja) {
                let p = parse(&s.keys);
                if p.leftover == 0 {
                    let run = runs.len();
                    runs.push(s.keys.clone());
                    // 전에 Shift+←/→로 고쳐 확정한 나눔이 있으면 그것을 쓴다
                    if let Some(lens) = crate::boundary::get(&s.keys) {
                        let mut a = 0;
                        let mut ok = true;
                        let mut pieces = Vec::new();
                        for (k, n) in lens.iter().enumerate() {
                            let piece = s.keys.get(a..a + n).map(str::to_string);
                            match piece {
                                Some(pc) if parse(&pc).leftover == 0 => pieces.push((pc, after && k == 0)),
                                _ => ok = false,
                            }
                            a += n;
                        }
                        if ok {
                            for (pc, af) in pieces {
                                specs.push((pc, None, af, Some(run)));
                            }
                            continue;
                        }
                    }
                    if let Some(conv) = self.mozc.conversion_ctx(&p.kana, &s.keys, after) {
                        if let Some(ranges) = split_by_readings(&s.keys, &conv.readings) {
                            for (k, (a, b)) in ranges.iter().enumerate() {
                                specs.push((s.keys[*a..*b].to_string(), Some(conv.segments[k].clone()), after && k == 0, Some(run)));
                            }
                            continue;
                        }
                    }
                    specs.push((s.keys.clone(), Some(shown.clone()), after, Some(run)));
                    continue;
                }
            }
            specs.push((s.keys.clone(), Some(shown.clone()), after, None));
        }
        if specs.len() < 2 {
            return None;
        }
        let mut parts = Vec::new();
        for (keys, default, after, run) in specs {
            let choices = match default {
                None => self.ja_part_choices(&keys, after),
                Some(default) => {
                    let mut choices = self.candidate_list_for(&keys, after);
                    // 지금 보이던 결과를 첫 후보로
                    if let Some(i) = choices.iter().position(|c| c.text() == default) {
                        let ch = choices.remove(i);
                        choices.insert(0, ch);
                    } else if let Some(first) = choices.first().cloned() {
                        choices.insert(0, Choice { texts: vec![default], mozc_pick: None, ..first });
                    }
                    choices
                }
            };
            if choices.is_empty() {
                return None;
            }
            parts.push(Part { keys, after_noun: after, choices, sel: 0, run });
        }
        Some(Parts { parts, focus: 0, runs, resized: false })
    }

    /// 일본어 문절 하나의 후보: 일본어 묶음을 앞에, 그중 Mozc의 첫 변환을 맨 앞에 (없으면 히라가나).
    fn ja_part_choices(&mut self, keys: &str, after: bool) -> Vec<Choice> {
        let list = self.candidate_list_for(keys, after);
        let (mut ja, rest): (Vec<Choice>, Vec<Choice>) = list.into_iter().partition(|c| c.group == "ja");
        if let Some(i) = ja.iter().position(|c| c.mozc_pick.is_some() && c.label == "ja") {
            let ch = ja.remove(i);
            ja.insert(0, ch);
        }
        ja.extend(rest);
        ja
    }

    /// Shift+←/→: 지금 문절의 오른쪽 경계를 가나 한 단위 줄이거나(왼쪽) 늘린다(오른쪽).
    /// 같은 일본어 구간 안에서만. 줄여서 남는 것은 다음 문절 앞에 붙이고(없으면 새 문절), 늘려서 다음 문절이 비면 없앤다.
    fn resize_part(&mut self, grow: bool) -> bool {
        let Some(ps) = &self.parts else { return false };
        let f = ps.focus;
        let Some(run) = ps.parts[f].run else { return false };
        let next_same = ps.parts.get(f + 1).is_some_and(|p| p.run == Some(run));
        let cur = ps.parts[f].keys.clone();
        let nxt = if next_same { ps.parts[f + 1].keys.clone() } else { String::new() };
        let joined = format!("{cur}{nxt}");
        let cuts = kana_cuts(&joined);
        let at = cur.len();
        let new_at = if grow {
            if !next_same {
                return false;
            }
            match cuts.iter().find(|&&c| c > at) {
                Some(&c) => c,
                None => return false,
            }
        } else {
            match cuts.iter().rev().find(|&&c| c < at && c > 0) {
                Some(&c) => c,
                None => return false,
            }
        };
        let (a, b) = (joined[..new_at].to_string(), joined[new_at..].to_string());
        let after = ps.parts[f].after_noun;
        let ca = self.ja_part_choices(&a, after);
        let cb = if b.is_empty() { Vec::new() } else { self.ja_part_choices(&b, false) };
        let Some(ps) = &mut self.parts else { return false };
        ps.parts[f] = Part { keys: a, after_noun: after, choices: ca, sel: 0, run: Some(run) };
        let pb = Part { keys: b.clone(), after_noun: false, choices: cb, sel: 0, run: Some(run) };
        match (next_same, b.is_empty()) {
            (true, true) => {
                ps.parts.remove(f + 1);
            }
            (true, false) => ps.parts[f + 1] = pb,
            (false, false) => ps.parts.insert(f + 1, pb),
            (false, true) => {}
        }
        ps.resized = true;
        true
    }

    /// 지금 표시할 후보: 후보창 선택 > 숫자로 고른 후보 > 자동 판정. (focused, ambiguous)
    fn current(&mut self) -> Option<(Choice, bool, bool)> {
        if let Some((list, sel)) = &self.open {
            return list.get(*sel).map(|c| (c.clone(), true, false));
        }
        if let Some(c) = &self.pinned {
            return Some((c.clone(), false, false));
        }
        if !self.sym.is_empty() {
            let sym = self.sym.clone();
            let (t, l) = symbol_variants(&sym, self.prev == Some(Lang::Ja)).into_iter().next()?;
            return Some((symbol_choice(&sym, t, l), false, false));
        }
        let dec = self.det.decide(&self.keys, self.prev);
        let t = dec.tokens.first()?.clone();
        let ambiguous = t.margin() < self.det.params().ambiguous;
        Some((self.choice(&t.chosen), false, ambiguous))
    }

    fn respond(&mut self) -> Response {
        let mut r = Response { eaten: true, ..Default::default() };
        if !self.composing() {
            return r;
        }
        if self.raw {
            r.preedit = vec![PreeditSegment { text: self.keys.clone(), lang: "raw".into(), ambiguous: false, focused: false }];
            return r;
        }
        if let Some(ps) = &self.parts {
            r.preedit = ps
                .parts
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let c = &p.choices[p.sel];
                    PreeditSegment { text: c.text(), lang: choice_lang(c).into(), ambiguous: false, focused: i == ps.focus }
                })
                .collect();
            let p = &ps.parts[ps.focus];
            r.candidates = Some(page_list(
                p.choices.iter().map(|c| c.text()).collect(),
                p.choices.iter().map(|c| c.label.clone()).collect(),
                p.sel,
            ));
            return r;
        }
        if let Some((c, focused, ambiguous)) = self.current() {
            r.preedit = c
                .cand
                .segments
                .iter()
                .zip(c.texts.iter())
                .map(|(s, t)| PreeditSegment {
                    text: t.clone(),
                    lang: s.lang.map(|l| l.code()).unwrap_or("other").into(),
                    ambiguous,
                    focused,
                })
                .collect();
        }
        if let Some((list, sel)) = &self.open {
            r.candidates = Some(page_list(
                list.iter().map(|c| c.text()).collect(),
                list.iter().map(|c| c.label.clone()).collect(),
                *sel,
            ));
        }
        r
    }

    /// 부분 변환 확정의 판정 학습.
    /// - 입력 전체: 부분마다 고른 형태를 이은 형태로 (한 부분이라도 바꿨으면 PICK_WEIGHT, 아니면 1).
    /// - 바꾼 부분: 그 부분 키만 따로 쳐도 반영되게 PICK_WEIGHT로.
    /// 사전 후보가 섞였거나 형태 길이가 입력과 맞지 않으면(기호 덩어리 등) 입력 전체는 남기지 않는다.
    fn learn_parts(&self, ps: &Parts) {
        // 자동 판정의 형태 (바꿔 골랐으면 감점). decide는 학습 기록을 잠그므로 먼저 구한다.
        let auto = self.det.decide(&self.keys, self.prev).tokens.first().map(|t| t.chosen.form.clone());
        let Ok(mut h) = self.history.lock() else { return };
        let mut whole: Form = Vec::new();
        let mut usable = true;
        let mut changed = false;
        for p in &ps.parts {
            let ch = &p.choices[p.sel];
            if ch.label == DICT || ch.cand.form.is_empty() {
                usable = false;
                continue;
            }
            if p.sel != 0 {
                changed = true;
                h.record_n(&p.keys, &ch.cand.form, PICK_WEIGHT);
            }
            for &(l, n) in &ch.cand.form {
                match whole.last_mut() {
                    Some((pl, pn)) if *pl == l => *pn += n,
                    _ => whole.push((l, n)),
                }
            }
        }
        let len: usize = whole.iter().map(|&(_, n)| n).sum();
        if usable && len == self.keys.chars().count() {
            h.record_n(&self.keys, &whole, if changed { PICK_WEIGHT } else { 1 });
            if let Some(a) = auto.filter(|a| changed && *a != whole) {
                h.record_wrong(&self.keys, &a, 1);
            }
        }
        if let Some(p) = &self.history_path {
            let _ = h.save(p);
        }
    }

    fn commit(&mut self, tail: &str) -> Response {
        let mut text;
        let deliberate;
        let mut segs: Vec<PreeditSegment> = Vec::new();
        if let Some(ps) = self.parts.take() {
            // 부분 변환: 부분마다 고른 후보를 이어 붙이고, 일본어 부분은 Mozc로 학습시킨다
            text = String::new();
            let mut last: Option<Lang> = None;
            for p in &ps.parts {
                let ch = &p.choices[p.sel];
                let t = ch.text();
                if ch.group == "ja" && ch.cand.form.len() == 1 && ch.cand.start() == Lang::Ja && !(is_kana_label(&ch.label) && ch.mozc_pick.is_none()) {
                    let kp = parse(&p.keys);
                    if kp.leftover == 0 {
                        let _ = self.mozc.commit_ctx(&kp.kana, &p.keys, ch.mozc_pick, p.after_noun);
                    }
                }
                if ch.label == HANJA && self.learn {
                    crate::hanja::learn(&ch.cand.segments[0].text, &t);
                }
                segs.push(seg(&t, choice_lang(ch)));
                text.push_str(&t);
                if let Some((l, _)) = ch.cand.form.last() {
                    last = Some(*l);
                }
            }
            if self.learn {
                self.learn_parts(&ps);
                // Shift+←/→로 고친 일본어 문절 나눔을 기억한다 (다음 부분 변환부터 그 나눔으로)
                if ps.resized {
                    for (id, run_keys) in ps.runs.iter().enumerate() {
                        let lens: Vec<usize> = ps.parts.iter().filter(|p| p.run == Some(id)).map(|p| p.keys.len()).collect();
                        crate::boundary::set(run_keys, &lens);
                    }
                }
            }
            if let Some(l) = last {
                self.run = if Some(l) == self.prev { self.run + 1 } else { 1 };
                self.prev = Some(l);
                self.det.set_language_run(self.run);
            }
        } else if !self.sym.is_empty() {
            // 기호 조합: 언어 문맥·학습은 바꾸지 않는다
            let c = self.current().map(|x| x.0);
            text = c.as_ref().map(|c| c.text()).unwrap_or_else(|| self.sym.clone());
            let lang = match c.as_ref().map(|c| c.label.as_str()) {
                Some("ja") | Some(FULLWIDTH) => "ja",
                _ => "other",
            };
            segs.push(seg(&text, lang));
        } else if self.raw {
            text = self.keys.clone();
            segs.push(seg(&text, "raw"));
        } else if let Some((c, _, _)) = {
            // 후보창에서 고른 확정인가 (current()보다 먼저: 열린 창·고른 후보 상태를 본다)
            deliberate = self.open.is_some() || self.pinned.is_some();
            self.current()
        } {
            // 일본어 구간은 Mozc로 확정 (학습). 전각 후보는 그대로.
            text = String::new();
            for (i, (s, shown)) in c.cand.segments.iter().zip(c.texts.iter()).enumerate() {
                if s.lang == Some(Lang::Ja) && c.label != FULLWIDTH && !(is_kana_label(&c.label) && c.mozc_pick.is_none()) {
                    let p = parse(&s.keys);
                    let after_noun = i > 0 && c.cand.segments[i - 1].lang == Some(Lang::En);
                    let committed =
                        if p.leftover == 0 { self.mozc.commit_ctx(&p.kana, &s.keys, c.mozc_pick, after_noun) } else { None };
                    let t = committed.as_deref().unwrap_or(shown);
                    text.push_str(t);
                    segs.push(seg(t, "ja"));
                } else {
                    text.push_str(shown);
                    let lang = if c.label == FULLWIDTH { "ja" } else { s.lang.map(|l| l.code()).unwrap_or("other") };
                    segs.push(seg(shown, lang));
                }
            }
            if c.label == HANJA && self.learn {
                crate::hanja::learn(&c.cand.segments[0].text, &text);
            }
            // 학습: 확정한 형태를 기록하고 저장한다 (사전 후보는 판정 학습에 넣지 않는다).
            // 후보창에서 직접 고른 것은 PICK_WEIGHT번 친 것으로: 한 번 고치면 바로 반영되게.
            // 후보창에서 자동 판정과 다른 형태를 골랐으면 자동 판정의 형태를 감점한다 (같은 실수 반복을 줄인다).
            // decide는 학습 기록을 잠그므로 잠그기 전에 구한다.
            let auto = if deliberate && c.label != DICT && self.learn {
                self.det.decide(&self.keys, self.prev).tokens.first().map(|t| t.chosen.form.clone()).filter(|f| *f != c.cand.form)
            } else {
                None
            };
            if c.label == DICT || !self.learn {
            } else if let Ok(mut h) = self.history.lock() {
                h.record_n(&self.keys, &c.cand.form, if deliberate { PICK_WEIGHT } else { 1 });
                if let Some(a) = &auto {
                    h.record_wrong(&self.keys, a, 1);
                }
                if let Some(p) = &self.history_path {
                    let _ = h.save(p);
                }
            }
            let l = if c.label == FULLWIDTH { Lang::En } else { c.cand.end() };
            self.run = if Some(l) == self.prev { self.run + 1 } else { 1 };
            self.prev = Some(l);
            self.det.set_language_run(self.run);
        } else {
            text = self.keys.clone();
            segs.push(seg(&text, "raw"));
        }
        text.push_str(tail);
        if !tail.is_empty() {
            segs.push(seg(tail, if tail == "\u{3000}" { "ja" } else { "other" }));
        }
        // 다음 일본어 변환의 앞 문맥 (샌드박스 연결은 남기지 않는다)
        if self.learn {
            self.note_commit_context(&text, &segs);
            // 앱별 언어 경향: 확정한 글자의 언어 (기호·친 그대로는 세지 않는다)
            let lang = segs.iter().rev().find_map(|s| match s.lang.as_str() {
                "ko" => Some(Lang::Ko),
                "en" => Some(Lang::En),
                "ja" if s.text.trim_matches('\u{3000}').trim().len() > 0 => Some(Lang::Ja),
                _ => None,
            });
            if let Some(l) = lang {
                crate::applangs::record(&self.app, l);
            }
        }
        self.clear();
        Response { eaten: true, commit: Some(text), commit_segments: segs, ..Default::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use engine::detector::History;

    /// 전역 상태(언어 고정)를 건드리는 시험은 하나씩 돈다
    static GLOBAL: Mutex<()> = Mutex::new(());

    fn models() -> Option<Models> {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../data/engine_model.json");
        Models::load(&p).ok()
    }

    fn session(m: &Models) -> Session<'_> {
        Session::new(m, Arc::new(Mutex::new(History::default())), None, None) // Mozc 없이 (가나 표시)
    }

    fn key(vk: u16, shift: bool) -> Key {
        Key { vk, shift, caps: false, ctrl: false, alt: false }
    }

    fn type_keys(s: &mut Session, text: &str) -> Response {
        let mut r = Response::default();
        for ch in text.chars() {
            r = match ch {
                '-' => s.key(&key(VK_OEM_MINUS, false)),
                _ => s.key(&key(ch.to_ascii_uppercase() as u16, ch.is_ascii_uppercase())),
            };
        }
        r
    }

    #[test]
    fn indicator_and_lock() {
        let _g = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
        let Some(m) = models() else { return };
        let mut s = session(&m);
        let st = crate::settings::Settings::default();
        let r = type_keys(&mut s, "dkssud");
        assert_eq!(s.indicator(&r), ipc::Indicator { lang: "ko".into(), locked: false });
        // 한/영: 조합을 확정하고 한국어 고정
        let r = s.cycle_lock(&st);
        assert_eq!(r.commit.as_deref(), Some("안녕"));
        assert_eq!(s.indicator(&r), ipc::Indicator { lang: "ko".into(), locked: true });
        // 고정 중에는 영어로 보일 키도 한국어
        let r = type_keys(&mut s, "hello");
        assert!(r.preedit.iter().all(|p| p.lang == "ko"), "{:?}", r.preedit);
        s.reset();
        crate::lock::set(None);
        s.apply_settings(&st);
    }

    #[test]
    fn deliberate_pick_learns_more() {
        let _g = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
        let Some(m) = models() else { return };
        let hist = Arc::new(Mutex::new(History::default()));
        let mut s = Session::new(&m, hist.clone(), None, None);
        // 그냥 확정: 1번
        type_keys(&mut s, "dkssud");
        let auto = s.det.decide("dkssud", s.prev).tokens[0].chosen.form.clone();
        s.key(&key(VK_RETURN, false));
        assert_eq!(hist.lock().unwrap().count("dkssud", &auto), 1.0);
        // 후보창에서 다른 형태를 골라 확정: PICK_WEIGHT번
        type_keys(&mut s, "dkssud");
        s.shift_tap();
        let (list, sel) = s.open.as_mut().expect("window");
        let i = list.iter().position(|c| c.label != DICT && c.cand.form != auto).expect("other form");
        *sel = i;
        let picked = list[i].cand.form.clone();
        s.key(&key(VK_RETURN, false));
        let h = hist.lock().unwrap();
        assert_eq!(h.count("dkssud", &picked), PICK_WEIGHT as f64);
        assert_eq!(h.count("dkssud", &auto), 1.0);
    }

    #[test]
    fn partial_conversion_learns() {
        let _g = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
        let Some(m) = models() else { return };
        let hist = Arc::new(Mutex::new(History::default()));
        let mut s = Session::new(&m, hist.clone(), None, None);
        // 부분 변환을 열었다가 그대로 확정: 입력 전체를 1번
        type_keys(&mut s, "APIfmf");
        s.shift_tap();
        assert!(s.parts.is_some(), "parts");
        let shown: Form = vec![(Lang::En, 3), (Lang::Ko, 3)];
        let r = s.key(&key(VK_RETURN, false));
        assert_eq!(r.commit.as_deref(), Some("API를"));
        assert_eq!(hist.lock().unwrap().count("APIfmf", &shown), 1.0);
        // 둘째 부분을 다른 형태로 바꿔 확정: 그 부분과 입력 전체를 PICK_WEIGHT번
        type_keys(&mut s, "APIfmf");
        s.shift_tap();
        let ps = s.parts.as_mut().expect("parts");
        let part = &mut ps.parts[1];
        let i = part.choices.iter().position(|c| c.label != DICT && c.cand.form != vec![(Lang::Ko, 3)]).expect("other form");
        part.sel = i;
        let picked = part.choices[i].cand.form.clone();
        let mut whole: Form = vec![(Lang::En, 3)];
        for &(l, n) in &picked {
            match whole.last_mut() {
                Some((pl, pn)) if *pl == l => *pn += n,
                _ => whole.push((l, n)),
            }
        }
        s.key(&key(VK_RETURN, false));
        let h = hist.lock().unwrap();
        assert_eq!(h.count("fmf", &picked), PICK_WEIGHT as f64);
        assert_eq!(h.count("APIfmf", &whole), PICK_WEIGHT as f64);
        assert_eq!(h.count("APIfmf", &shown), 1.0);
    }

    #[test]
    fn fullwidth_and_symbols_grouped_last() {
        let Some(m) = models() else { return };
        let mut s = session(&m);
        type_keys(&mut s, "arigatou");
        s.shift_tap();
        let (list, _) = s.open.as_ref().expect("window");
        let first_sym = list.iter().position(|c| c.group == SYM_GROUP).expect("fullwidth candidate");
        assert!(list[first_sym..].iter().all(|c| c.group == SYM_GROUP), "{:?}", list.iter().map(|c| (&c.group, c.text())).collect::<Vec<_>>());
        assert_eq!(list[first_sym].label, FULLWIDTH);
        // 일본어 묶음에는 전각 로마자가 없다
        assert!(list.iter().filter(|c| c.group == "ja").all(|c| c.label != FULLWIDTH));
        // 기호 조합도 기호·전각 변형은 맨 뒤
        s.reset();
        type_keys(&mut s, "-");
        let list = s.candidate_list();
        let first_sym = list.iter().position(|c| c.group == SYM_GROUP).expect("symbol variants");
        assert!(list[first_sym..].iter().all(|c| c.group == SYM_GROUP));
    }

    #[test]
    fn mozc_latin_variants_leave_japanese_group() {
        let half = latin_variant("arigatou", "ARIGATOU").flatten().expect("half");
        assert_eq!((half.group.as_str(), half.label.as_str()), ("en", "en"));
        assert_eq!(half.cand.form, vec![(Lang::En, 8)]);
        let full = latin_variant("arigatou", "ａｒｉｇａｔｏｕ").flatten().expect("full");
        // 친 철자와 다른 로마자(tukue에 대한 tsukue)는 뺀다
        assert!(latin_variant("tukue", "tsukue").is_some_and(|c| c.is_none()));
        assert!(latin_variant("tukue", "ＴＳＵＫＵＥ").is_some_and(|c| c.is_none()));
        assert_eq!((full.group.as_str(), full.label.as_str()), (SYM_GROUP, FULLWIDTH));
        // 얼굴 문자·가나·한자·숫자만은 그대로 일본어
        assert!(latin_variant("arigatou", "m(_ _)m").is_none());
        assert!(latin_variant("arigatou", "有難う").is_none());
        assert!(latin_variant("ichi", "１").is_none());
        // 묶음을 나누면 영어 묶음과 전각 묶음으로 간다
        let ja = Choice { group: "ja".into(), label: "ja".into(), ..full.clone() };
        let list = regroup(vec![ja.clone(), full.clone(), half.clone(), ja]);
        assert_eq!(list.iter().map(|c| c.group.as_str()).collect::<Vec<_>>(), vec!["ja", "ja", "en", SYM_GROUP]);
    }

    #[test]
    fn japanese_commit_becomes_context() {
        let Some(m) = models() else { return };
        let mut s = session(&m);
        type_keys(&mut s, "watashiha");
        s.key(&key(VK_SPACE, false));
        assert_eq!(s.ja_context.as_ref().map(|c| c.0.as_str()), Some("わたしは\u{3000}"));
        assert_eq!(s.mozc.context.as_deref(), Some("わたしは\u{3000}"));
        // 다른 언어를 확정하면 버린다
        type_keys(&mut s, "hello");
        s.key(&key(VK_RETURN, false));
        assert!(s.ja_context.is_none() && s.mozc.context.is_none());
        // reset(입력칸 바뀜)도 버린다
        type_keys(&mut s, "watashiha");
        s.key(&key(VK_RETURN, false));
        assert!(s.ja_context.is_some());
        s.reset();
        assert!(s.ja_context.is_none());
    }

    #[test]
    fn kana_cut_points() {
        assert_eq!(kana_cuts("watashiha"), vec![0, 2, 4, 7, 9]);
        assert_eq!(kana_cuts("kitte"), vec![0, 2, 5]); // っ는 앞 문절에 붙지 않는다 (kit|te 불가)
    }

    #[test]
    fn shift_arrows_move_japanese_segment_boundary() {
        let _g = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
        let Some(m) = models() else { return };
        crate::boundary::reset_for_test();
        let mut s = session(&m);
        type_keys(&mut s, "Youtubenidougawoageta");
        s.shift_tap();
        let keys_of = |s: &Session| s.parts.as_ref().map(|p| p.parts.iter().map(|x| x.keys.clone()).collect::<Vec<_>>()).unwrap_or_default();
        let before = keys_of(&s);
        assert!(before.len() >= 2, "{before:?}");
        let ja = before.iter().position(|k| k.starts_with("ni")).expect("japanese part");
        s.parts.as_mut().unwrap().focus = ja;
        let shift = |vk| Key { vk, shift: true, caps: false, ctrl: false, alt: false };
        // 줄이기: 마지막 가나 단위가 다음 문절로
        let whole = before[ja].clone();
        s.key(&shift(VK_LEFT));
        let after = keys_of(&s);
        assert_eq!(after[ja], whole[..whole.len() - 2], "{after:?}");
        assert_eq!(after[ja + 1], "ta");
        assert!(s.parts.as_ref().unwrap().parts[ja + 1].choices[0].group == "ja");
        // 늘리기: 다시 붙는다 (다음 문절이 비면 없어진다)
        s.key(&shift(VK_RIGHT));
        assert_eq!(keys_of(&s), before);
        // 줄여서 확정하면 나눔을 기억해, 다음 부분 변환이 그 나눔으로 시작한다
        s.key(&shift(VK_LEFT));
        s.key(&key(VK_RETURN, false));
        type_keys(&mut s, "Youtubenidougawoageta");
        s.shift_tap();
        let again = keys_of(&s);
        assert_eq!(again[ja + 1], "ta", "{again:?}");
        crate::boundary::reset_for_test();
    }

    #[test]
    fn implausible_mixed_candidates_are_dropped() {
        let Some(m) = models() else { return };
        let mut s = session(&m);
        for keys in ["arigatou", "dkssud", "watashiha", "hello"] {
            s.reset();
            type_keys(&mut s, keys);
            for c in s.candidate_list() {
                if c.cand.form.len() > 1 || c.group == "mix" {
                    let ok = c.cand.segments.iter().all(|g| g.lang.is_none_or(|l| s.det.segment_plausible(l, &g.keys)));
                    assert!(ok, "{keys}: {}", c.text());
                }
            }
        }
        // 칠 법한 섞인 형태는 남는다
        s.reset();
        type_keys(&mut s, "APIfmf");
        assert!(s.candidate_list().iter().any(|c| c.text() == "API를"));
    }

    #[test]
    fn kunrei_spelling_is_japanese_like_hepburn() {
        let Some(m) = models() else { return };
        let mut s = session(&m);
        for (hep, kun) in [("chikara", "tikara"), ("tsukue", "tukue"), ("jisho", "zisyo"), ("fuji", "huzi"), ("chotto", "tyotto")] {
            for keys in [hep, kun] {
                s.reset();
                let r = type_keys(&mut s, keys);
                assert!(r.preedit.iter().all(|p| p.lang == "ja"), "{keys}: {:?}", r.preedit);
            }
        }
    }

    #[test]
    fn typed_as_is_candidate() {
        let _g = GLOBAL.lock().unwrap_or_else(|e| e.into_inner()); // 숨긴 후보 목록을 함께 쓰는 시험과 겹치지 않게
        let Some(m) = models() else { return };
        let mut s = session(&m);
        for keys in ["dkssud", "watashiha"] {
            s.reset();
            type_keys(&mut s, keys);
            let list = s.candidate_list();
            let i = list.iter().position(|c| c.text() == keys).unwrap_or_else(|| panic!("{keys}: no as-typed candidate"));
            assert_eq!(list[i].group, "en");
        }
    }

    #[test]
    fn ctrl_delete_hides_candidate() {
        let _g = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
        let Some(m) = models() else { return };
        let path = std::env::temp_dir().join(format!("multilang-ime-test-{}-hidden.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        crate::userdict::hidden_for_test(path.clone());
        let mut s = session(&m);
        type_keys(&mut s, "dkssud");
        s.shift_tap();
        let (list, sel) = s.open.clone().expect("window");
        let gone = list[sel].text();
        let ctrl_del = Key { vk: VK_DELETE, shift: false, caps: false, ctrl: true, alt: false };
        assert!(s.test(&ctrl_del).eaten);
        s.key(&ctrl_del);
        let (after, _) = s.open.as_ref().expect("window stays open");
        assert_eq!(after.len(), list.len() - 1);
        assert!(after.iter().all(|c| c.text() != gone));
        // 다음에 같은 키를 쳐도 후보창에 없다
        s.reset();
        type_keys(&mut s, "dkssud");
        assert!(s.candidate_list().iter().all(|c| c.text() != gone));
        crate::userdict::hidden_for_test(std::env::temp_dir().join("multilang-ime-test-none.json"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn kana_conversions() {
        assert_eq!(to_katakana("きゃっと〜ー"), "キャット〜ー");
        assert_eq!(to_halfwidth_katakana("ガッコウ"), "ｶﾞｯｺｳ");
        assert_eq!(to_halfwidth_katakana("パーティー"), "ﾊﾟｰﾃｨｰ");
        assert_eq!(to_halfwidth_katakana("ヴァイオリン"), "ｳﾞｧｲｵﾘﾝ");
        assert_eq!(to_halfwidth_katakana("ヲンヮ"), "ｦﾝﾜ");
        assert_eq!(to_halfwidth_katakana("ポケモン"), "ﾎﾟｹﾓﾝ");
        assert_eq!(to_halfwidth_katakana("ジュース"), "ｼﾞｭｰｽ");
        assert_eq!(to_halfwidth_katakana("ヅヂブベ"), "ﾂﾞﾁﾞﾌﾞﾍﾞ");
    }

    #[test]
    fn kana_candidates_first() {
        let Some(m) = models() else { return };
        let mut s = session(&m);
        type_keys(&mut s, "arigatou");
        let list = s.shift_tap().candidates.expect("window");
        let i = list.items.iter().position(|t| t == "ありがとう").expect("hiragana");
        assert_eq!(list.items[i + 1], "アリガトウ");
        assert_eq!(list.items[i + 2], "ｱﾘｶﾞﾄｳ");
        assert_eq!(list.labels[i], "ひらがな");
        // Mozc 없이 보이는 것은 ありがとう이므로 첫 Shift 탭은 가타카나
        assert_eq!(list.items[list.selected], "アリガトウ");
        let r = s.key(&key(VK_RETURN, false));
        assert_eq!(r.commit.as_deref(), Some("アリガトウ"));
    }

    #[test]
    fn user_dictionary() {
        let Some(m) = models() else { return };
        crate::userdict::set_for_test(&[("ghub", "GitHub"), ("yrsk", "よろしくお願いします"), ("yrsk", "宜しく")]);
        let mut s = session(&m);
        type_keys(&mut s, "yrsk");
        let list = s.shift_tap().candidates.expect("window");
        assert_eq!(list.items[0], "よろしくお願いします");
        assert_eq!(list.items[1], "宜しく");
        assert_eq!(list.labels[0], "사전");
        assert_eq!(list.selected, 0, "첫 Shift 탭이 사전 후보를 고른다");
        let r = s.key(&key(VK_RETURN, false));
        assert_eq!(r.commit.as_deref(), Some("よろしくお願いします"));
        // 대소문자 무시
        type_keys(&mut s, "GHub");
        let list = s.shift_tap().candidates.expect("window");
        assert_eq!(list.items[0], "GitHub");
    }

    #[test]
    fn page_helpers() {
        assert_eq!(page_start(0), 0);
        assert_eq!(page_start(8), 0);
        assert_eq!(page_start(9), 9);
        // 20개 = 3쪽 (0, 9, 18)
        assert_eq!(page_move(3, 20, true), 9);
        assert_eq!(page_move(9, 20, true), 18);
        assert_eq!(page_move(19, 20, true), 0);
        assert_eq!(page_move(0, 20, false), 18);
        let items: Vec<String> = (0..20).map(|i| i.to_string()).collect();
        let l = page_list(items.clone(), items.clone(), 10);
        assert_eq!((l.items.len(), l.selected, l.page, l.pages), (9, 1, 2, 3));
        assert_eq!(l.items[0], "9");
        let l = page_list(items.clone(), items, 19);
        assert_eq!((l.items.len(), l.selected, l.page), (2, 1, 3));
        let few: Vec<String> = (0..5).map(|i| i.to_string()).collect();
        let l = page_list(few.clone(), few, 2);
        assert_eq!((l.items.len(), l.page, l.pages), (5, 0, 0));
    }

    #[test]
    fn hanja_many_pages() {
        let Some(m) = models() else { return };
        // 한자 후보가 많은 읽기: 한 쪽(9개)을 넘어 Page Down과 숫자로 2쪽의 후보를 고른다
        let many: Vec<String> = (0..25).map(|i| char::from_u32(0x4E00 + i).unwrap().to_string()).collect();
        let refs: Vec<&str> = many.iter().map(|s| s.as_str()).collect();
        crate::hanja::load_for_test(&[("가", &refs)]);
        let mut s = session(&m);
        type_keys(&mut s, "rk");
        // 첫 Shift 탭은 다음 언어 묶음(영어)으로 가므로 한자 25개 뒤의 쪽이 열린다
        let first = s.shift_tap().candidates.expect("window");
        assert!(first.pages >= 3 && first.page >= 3, "page {}/{}", first.page, first.pages);
        let r = s.key(&key(VK_PRIOR, false));
        let second = r.candidates.expect("window");
        assert_eq!(second.page, first.page - 1);
        assert_eq!(second.selected, 0);
        let want = second.items[2].clone();
        let r = s.key(&key(0x33, false)); // 숫자 3: 2쪽의 세 번째
        assert_eq!(r.preedit_text(), want);
    }

    #[test]
    fn language_selection() {
        let _g = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
        let Some(m) = models() else { return };
        let mut s = session(&m);
        let mut st = crate::settings::Settings::default();
        // 일본어를 끄면 로마자 일본어도 일본어로 판정하지 않는다
        st.languages.ja = false;
        s.apply_settings(&st);
        let r = type_keys(&mut s, "watashiha");
        assert!(r.preedit.iter().all(|p| p.lang != "ja"), "{:?}", r.preedit);
        let list = s.shift_tap().candidates.unwrap_or_default();
        assert!(list.labels.iter().all(|l| !l.contains("ja")), "{:?}", list.labels);
        s.reset();
        // 한국어를 끄면 두벌식 한국어도 한국어가 아니다
        st.languages = crate::settings::Languages { ko: false, ja: true };
        s.apply_settings(&st);
        let r = type_keys(&mut s, "dkssud");
        assert!(r.preedit.iter().all(|p| p.lang != "ko"), "{:?}", r.preedit);
        s.reset();
        s.apply_settings(&crate::settings::Settings::default());
        let r = type_keys(&mut s, "dkssud");
        assert_eq!(r.preedit_text(), "안녕");
    }

    #[test]
    fn app_disabled_matching() {
        let st = crate::settings::Settings { disabled_apps: vec!["Game.exe".into(), "photoshop".into()], ..Default::default() };
        assert!(st.app_disabled("game.EXE"));
        assert!(st.app_disabled("Photoshop.exe"));
        assert!(!st.app_disabled("notepad.exe"));
        assert!(!st.app_disabled(""));
    }

    #[test]
    fn hanja_candidates() {
        let Some(m) = models() else { return };
        crate::hanja::load_for_test(&[("학교", &["學校", "學敎"])]);
        let mut s = session(&m);
        type_keys(&mut s, "gkrry");
        let list = s.shift_tap().candidates.expect("window");
        let i = list.items.iter().position(|t| t == "學校").expect("hanja candidate");
        assert_eq!(list.labels[i], "漢");
        assert!(list.items.iter().any(|t| t == "學敎"));
        // 고르면 한자로 확정되고, 다음에는 고른 것이 먼저
        s.key(&key(0x31 + i as u16, false)); // 숫자 (1~5 안일 때만)
        if i < 5 {
            assert_eq!(s.key(&key(VK_SPACE, false)).commit.as_deref(), Some("學校 "));
        }
        crate::hanja::learn("학교", "學敎");
        crate::hanja::learn("학교", "學敎");
        assert_eq!(crate::hanja::candidates("학교", 9)[0], "學敎");
    }

    #[test]
    fn strip_placeholder_noun() {
        let c = mozc::Conversion {
            segments: vec!["これに".into(), "動画を".into(), "上げた".into()],
            readings: vec!["これに".into(), "どうがを".into(), "あげた".into()],
            candidates: vec![(0, "これに".into()), (1, "此れに".into()), (2, "これ荷".into())],
        };
        let s = strip_noun(&c).unwrap();
        assert_eq!(s.text(), "に動画を上げた");
        assert_eq!(s.candidates, vec![(0, "に".to_string()), (2, "荷".to_string())]);
        let c2 = mozc::Conversion { segments: vec!["此れに".into()], readings: vec!["これに".into()], candidates: vec![] };
        assert!(strip_noun(&c2).is_none());
    }

    #[test]
    fn mozc_kana_compare() {
        assert!(same_kana("こんぴゅー", "こんぴゅー"));
        assert!(same_kana("こｎ", "こん"));
        assert!(!same_kana("こｎ", "こな"));
    }

    #[test]
    fn korean_and_english() {
        let Some(m) = models() else { return };
        let mut s = session(&m);
        assert_eq!(type_keys(&mut s, "dkssudgktpdy").preedit_text(), "안녕하세요");
        assert_eq!(s.key(&key(VK_SPACE, false)).commit.as_deref(), Some("안녕하세요 "));
        assert_eq!(type_keys(&mut s, "hello").preedit_text(), "hello");
        assert_eq!(s.key(&key(VK_RETURN, false)).commit.as_deref(), Some("hello"));
        assert_eq!(type_keys(&mut s, "APIfmf").preedit_text(), "API를");
    }

    #[test]
    fn japanese_kana_dash_and_punctuation() {
        let Some(m) = models() else { return };
        let mut s = session(&m);
        assert_eq!(type_keys(&mut s, "watashiha").preedit_text(), "わたしは");
        assert_eq!(s.key(&key(VK_SPACE, false)).commit.as_deref(), Some("わたしは\u{3000}")); // 일본어는 확정 + 전각 공백
        // 장음: 글자 뒤 '-'는 단어 안의 ー
        assert_eq!(type_keys(&mut s, "ko-hi-").preedit_text(), "こーひー");
        // 일본어 문맥의 마침표: 단어를 확정하고 기호 조합 。을 시작한다
        assert!(s.test(&key(0xBE, false)).eaten);
        let r = s.key(&key(0xBE, false));
        assert_eq!(r.commit.as_deref(), Some("こーひー"));
        assert_eq!(r.preedit_text(), "。");
        // 다음 기호는 이어 붙는다 (、는 따로 확정되지 않고 조합 안에서 。、)
        assert_eq!(s.key(&key(0xBC, false)).preedit_text(), "。、");
        // Space: 일본어 문맥이면 공백 없이 확정
        assert_eq!(s.key(&key(VK_SPACE, false)).commit.as_deref(), Some("。、\u{3000}"));
    }

    #[test]
    fn escape_backspace_and_flush() {
        let Some(m) = models() else { return };
        let mut s = session(&m);
        type_keys(&mut s, "dkssud");
        let r = s.key(&key(VK_ESCAPE, false));
        assert_eq!(r.preedit_text(), "dkssud");
        assert_eq!(r.preedit[0].lang, "raw");
        assert!(s.key(&key(VK_ESCAPE, false)).preedit.is_empty());
        type_keys(&mut s, "gks");
        assert_eq!(s.key(&key(VK_BACK, false)).preedit_text(), "하");
        // 한국어 문맥의 마침표: 단어를 확정하고 기호 조합 '.'
        let r = s.key(&key(0xBE, false));
        assert_eq!(r.commit.as_deref(), Some("하"));
        assert_eq!(r.preedit_text(), ".");
        assert_eq!(s.flush().commit.as_deref(), Some("."));
        assert!(!s.test(&key(VK_SPACE, false)).eaten);
    }

    #[test]
    fn untrusted_connection_does_not_learn() {
        let Some(m) = models() else { return };
        let mut s = session(&m);
        s.set_learning(false);
        let first = type_keys(&mut s, "go").preedit_text();
        let list = s.shift_tap().candidates.expect("candidate window");
        let sel = list.selected;
        if is_kana_label(&list.labels[sel]) {
            return;
        }
        s.key(&key(0x31 + sel as u16, false));
        let committed = s.key(&key(VK_SPACE, false)).commit.unwrap_or_default();
        assert!(committed.starts_with(&list.items[sel]));
        // 확정은 되지만 기록되지 않는다: 같은 키의 1위가 그대로
        assert_eq!(s.history.lock().unwrap().len(), 0);
        s.reset();
        assert_eq!(type_keys(&mut s, "go").preedit_text(), first);
    }

    #[test]
    fn candidate_window_and_learning() {
        let Some(m) = models() else { return };
        let mut s = session(&m);
        let first = type_keys(&mut s, "go").preedit_text();
        let r = s.shift_tap();
        let list = r.candidates.clone().expect("candidate window");
        assert!(list.items.len() >= 2);
        // 처음 선택은 다음 언어 묶음의 첫 후보 (go → 해)
        let sel = list.selected;
        assert!(sel >= 1 && sel < 5, "{:?}", list.items);
        assert_eq!(r.preedit_text(), list.items[sel]);
        assert!(r.preedit[0].focused);
        let second = list.items[sel].clone();
        assert_ne!(first, second);
        // Backspace: 후보창 닫고 친 키 그대로(로마자)
        let r = s.key(&key(VK_BACK, false));
        assert_eq!(r.preedit_text(), "go");
        assert_eq!(r.preedit[0].lang, "raw");
        assert!(r.candidates.is_none());
        s.reset();
        assert_eq!(type_keys(&mut s, "go").preedit_text(), first);
        // 다시 열고 숫자로 고른 뒤 Space로 확정
        s.shift_tap();
        assert_eq!(s.key(&key(0x31 + sel as u16, false)).preedit_text(), second);
        let committed = s.key(&key(VK_SPACE, false)).commit.unwrap_or_default();
        assert!(committed.starts_with(&second));
        // 학습: 같은 키를 다시 치면 고른 후보가 1위
        // (가나 변환 후보는 Mozc가 학습하므로, Mozc 없는 이 시험에서는 확인하지 않는다)
        s.reset();
        if !is_kana_label(&list.labels[sel]) {
            assert_eq!(type_keys(&mut s, "go").preedit_text(), second);
        }
    }

    #[test]
    fn candidate_order_and_fullwidth() {
        let Some(m) = models() else { return };
        let mut s = session(&m);
        type_keys(&mut s, "go");
        let list = s.shift_tap().candidates.expect("window");
        // 완성되지 않은 한국어 글자가 섞인 후보(gㅐ)는 정상 후보보다 뒤
        if let (Some(b), Some(g)) = (list.items.iter().position(|t| t.contains('ㅐ')), list.items.iter().position(|t| t == "go")) {
            assert!(b > g, "{:?}", list.items);
        }
        assert!(list.items.iter().any(|t| t == "ｇｏ"), "{:?}", list.items);
        // ㅋㅋ는 낮추지 않는다
        let mut s2 = session(&m);
        type_keys(&mut s2, "zz");
        assert_eq!(s2.shift_tap().candidates.expect("window").items[0], "ㅋㅋ");
    }

    #[test]
    fn arrow_keys_move_selection() {
        let Some(m) = models() else { return };
        let mut s = session(&m);
        type_keys(&mut s, "go");
        // 후보창이 없을 때 방향키는 먼저 확정하고 앱에 넘긴다
        assert!(s.test(&key(VK_DOWN, false)).flush_first);
        let list = s.shift_tap().candidates.expect("window");
        let n = list.items.len();
        let sel = list.selected;
        assert!(s.test(&key(VK_DOWN, false)).eaten);
        assert_eq!(s.key(&key(VK_DOWN, false)).candidates.unwrap().selected, (sel + 1) % n);
        assert_eq!(s.key(&key(VK_UP, false)).candidates.unwrap().selected, sel);
        for _ in 0..sel {
            s.key(&key(VK_LEFT, false));
        }
        assert_eq!(s.key(&key(VK_UP, false)).candidates.unwrap().selected, n - 1);
    }

    #[test]
    fn all_languages_and_tab_groups() {
        let Some(m) = models() else { return };
        crate::hanja::load_for_test(&[("해", &["海", "害"])]);
        let mut s = session(&m);
        // go: 문맥과 상관없이 영어(go, ｇｏ), 한국어(해 + 한자), 일본어(ご, Mozc 없으면 가나) 묶음이 모두 나온다
        type_keys(&mut s, "go");
        let list = s.shift_tap().candidates.unwrap();
        for want in ["go", "ｇｏ", "해", "海", "ご"] {
            assert!(list.items.iter().any(|t| t == want), "{want} missing: {:?}", list.items);
        }
        // 묶음 시작 위치들
        let lang_of = |t: &str| match t {
            "go" | "ｇｏ" => "en",
            "해" | "海" | "害" => "ko",
            "ご" | "ゴ" | "ｺﾞ" => "ja",
            _ => "mix",
        };
        let starts: Vec<usize> =
            (0..list.items.len()).filter(|&i| i == 0 || lang_of(&list.items[i]) != lang_of(&list.items[i - 1])).collect();
        // 처음 선택은 두 번째 묶음의 첫 후보 (일본어가 1위면 다음 변환 후보)
        assert!(list.selected == starts[1] || (lang_of(&list.items[0]) == "ja" && list.selected == 1), "{:?} sel {}", list.items, list.selected);
        // Tab: 다음 묶음의 첫 후보, Shift+Tab: 이전 묶음
        let cur = starts.iter().rposition(|&x| x <= list.selected).unwrap();
        let t = s.key(&key(VK_TAB, false)).candidates.unwrap();
        assert_eq!(t.selected, starts[(cur + 1) % starts.len()], "{:?}", t.items);
        let b = s.key(&key(VK_TAB, true)).candidates.unwrap();
        assert_eq!(b.selected, starts[cur]);
    }

    #[test]
    fn split_keys_by_mozc_readings() {
        let r = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(split_by_readings("kyouhaiitennkidesu", &r(&["きょうは", "いいてんきです"])), Some(vec![(0, 6), (6, 18)]));
        assert_eq!(split_by_readings("kaigishitsuwoyoyakushita", &r(&["かいぎしつを", "よやくした"])), Some(vec![(0, 13), (13, 24)]));
        // nn (ん) 과 っ 을 앞 문절이 다 먹는다
        assert_eq!(split_by_readings("konnnichiha", &r(&["こんにちは"])), None);
        assert_eq!(split_by_readings("kannnaimatte", &r(&["かんない", "まって"])), Some(vec![(0, 7), (7, 12)]));
        assert_eq!(split_by_readings("abc", &r(&["きょう", "は"])), None);
    }

    #[test]
    fn parts_conversion_with_arrows() {
        let Some(m) = models() else { return };
        let mut s = session(&m);
        // API를: 영어 + 한국어 두 부분 (Mozc 없이도 언어 구간으로 나뉜다)
        assert_eq!(type_keys(&mut s, "APIfmf").preedit_text(), "API를");
        let r = s.shift_tap();
        assert_eq!(r.preedit.len(), 2);
        assert!(r.preedit[0].focused && !r.preedit[1].focused);
        assert_eq!(r.candidates.as_ref().unwrap().items[0], "API");
        // → 로 다음 부분, 후보는 그 부분의 것
        let r = s.key(&key(VK_RIGHT, false));
        assert!(r.preedit[1].focused);
        let items = r.candidates.unwrap().items;
        assert_eq!(items[0], "를");
        assert!(items.iter().any(|t| t == "fmf"), "{items:?}");
        // ↓ 로 그 부분의 다음 후보, 앞 부분은 그대로
        let r = s.key(&key(VK_DOWN, false));
        assert_eq!(r.preedit[0].text, "API");
        assert_ne!(r.preedit[1].text, "를");
        let changed = r.preedit_text();
        // ← 로 돌아가도 고른 것은 유지
        let r = s.key(&key(VK_LEFT, false));
        assert!(r.preedit[0].focused);
        assert_eq!(r.preedit_text(), changed);
        // Space: 이어 붙여 확정
        let c = s.key(&key(VK_SPACE, false)).commit.unwrap();
        assert!(c.starts_with(&changed), "{c}");
        // 한 부분짜리 입력은 지금처럼 후보창 하나
        type_keys(&mut s, "go");
        assert!(s.shift_tap().candidates.is_some());
        assert!(s.parts.is_none());
    }

    #[test]
    fn ja_space_modes() {
        let Some(m) = models() else { return };
        // 기본(commit): 확정 + 전각 공백. 조합이 없을 때 Space는 문맥과 상관없이 앱에 넘긴다 (전각은 Shift+Space)
        let mut s = session(&m);
        s.ja_space_override = Some(crate::settings::JaSpace::Commit);
        type_keys(&mut s, "watashiha");
        assert_eq!(s.key(&key(VK_SPACE, false)).commit.as_deref(), Some("わたしは\u{3000}"));
        assert!(!s.test(&key(VK_SPACE, false)).eaten);
        // 한국어 문맥은 그대로 확정 + 공백
        type_keys(&mut s, "dkssud");
        assert_eq!(s.key(&key(VK_SPACE, false)).commit.as_deref(), Some("안녕 "));
        assert!(!s.test(&key(VK_SPACE, false)).eaten);

        // continue: 확정하지 않고 이어 간다 → 문장 한 번에, 마침표에서 확정
        let mut s = session(&m);
        s.ja_space_override = Some(crate::settings::JaSpace::Continue);
        type_keys(&mut s, "watashiha");
        let r = s.key(&key(VK_SPACE, false));
        assert!(r.commit.is_none());
        assert_eq!(r.preedit_text(), "わたしは");
        let r = type_keys(&mut s, "gakuseidesu");
        assert_eq!(r.preedit_text(), "わたしはがくせいです");
        assert_eq!(s.key(&key(0xBE, false)).commit.as_deref(), Some("わたしはがくせいです"));
        s.reset();
        // 이어서 변환 중 한국어 단어가 오면 앞의 일본어를 확정하고 한국어만 조합
        type_keys(&mut s, "watashiha");
        s.key(&key(VK_SPACE, false));
        let r = type_keys(&mut s, "dk");
        assert_eq!(r.preedit_text(), "아");
        let r = type_keys(&mut s, "ssud");
        assert_eq!(r.preedit_text(), "안녕");
        assert_eq!(s.key(&key(VK_SPACE, false)).commit.as_deref(), Some("안녕 "));
    }

    #[test]
    fn shift_space_is_fullwidth_space() {
        let Some(m) = models() else { return };
        let mut s = session(&m);
        // 조합이 없을 때도 먹고 전각 공백만 넣는다
        assert!(s.test(&key(VK_SPACE, true)).eaten);
        assert_eq!(s.key(&key(VK_SPACE, true)).commit.as_deref(), Some("\u{3000}"));
        // 조합 중이면 확정 + 전각 공백
        type_keys(&mut s, "watashiha");
        assert_eq!(s.key(&key(VK_SPACE, true)).commit.as_deref(), Some("わたしは\u{3000}"));
        // 조합이 없을 때 보통 Space는 문맥과 상관없이 앱에 넘긴다 (반각 공백)
        assert!(!s.test(&key(VK_SPACE, false)).eaten);
    }

    #[test]
    fn symbol_composition_and_variants() {
        let Some(m) = models() else { return };
        let mut s = session(&m);
        // 기호는 조합으로 들어가고, Shift 탭으로 변형 후보
        assert!(s.test(&key(0xBF, true)).eaten); // ?
        assert_eq!(s.key(&key(0xBF, true)).preedit_text(), "?");
        let list = s.shift_tap().candidates.unwrap();
        assert!(list.items.iter().any(|t| t == "？"), "{:?}", list.items);
        assert!(list.items.iter().any(|t| t == "⁉"), "{:?}", list.items);
        // 글자를 치면 기호를 확정하고 글자 조합 시작
        let r = s.key(&key(b'D' as u16, false));
        assert!(r.commit.is_some());
        s.reset();
        // -> 는 화살표 후보
        s.key(&key(0xBD, false));
        assert_eq!(s.key(&key(0xBE, true)).preedit_text(), "->");
        let list = s.shift_tap().candidates.unwrap();
        assert!(list.items.iter().any(|t| t == "→"), "{:?}", list.items);
        s.reset();
        // 숫자: 전각·원 숫자
        s.key(&key(0x33, false));
        let list = s.shift_tap().candidates.unwrap();
        for want in ["3", "３", "③", "三"] {
            assert!(list.items.iter().any(|t| t == want), "{want}: {:?}", list.items);
        }
        // 기호 조합 중 Backspace는 한 글자씩
        s.reset();
        s.key(&key(0x31, true));
        s.key(&key(0x31, true));
        assert_eq!(s.key(&key(VK_BACK, false)).preedit_text(), "!");
    }

    #[test]
    fn typing_with_window_open_commits_selection() {
        let Some(m) = models() else { return };
        let mut s = session(&m);
        type_keys(&mut s, "go");
        let sel = s.shift_tap().preedit_text();
        let r = s.key(&key(b'D' as u16, false));
        assert_eq!(r.commit.as_deref(), Some(sel.as_str()));
        assert!(!r.preedit_text().is_empty());
    }

    #[test]
    fn long_vowel_after_english_looking_token() {
        let Some(m) = models() else { return };
        // 앞 토큰(me, to, so)이 영어로 판정돼도 '-'는 장음으로 조합에 들어간다
        for (keys, want) in [("me-ru", "めーる"), ("to-ru", "とーる"), ("so-su", "そーす"), ("be-su", "べーす")] {
            let mut s = session(&m);
            let r = type_keys(&mut s, keys);
            assert!(r.commit.is_none(), "{keys}: committed {:?}", r.commit);
            assert_eq!(r.preedit_text(), want, "{keys}");
        }
        // 가나로 읽히지 않는 단어 뒤 '-'는 지금처럼 기호 (영어 하이픈)
        let mut s = session(&m);
        type_keys(&mut s, "well");
        let r = s.key(&key(VK_OEM_MINUS, false));
        assert_eq!(r.commit.as_deref(), Some("well"));
        assert_eq!(r.preedit_text(), "-");
    }

    #[test]
    fn long_vowel_suggestion_from_pronunciation() {
        assert_eq!(long_vowel_keys("koohii").as_deref(), Some("ko-hi-"));
        assert_eq!(long_vowel_keys("raamen").as_deref(), Some("ra-men"));
        assert_eq!(long_vowel_keys("kyuu").as_deref(), Some("kyu-"));
        assert_eq!(long_vowel_keys("toukyou"), None);
        assert_eq!(long_vowel_keys("sakura"), None);
        let Some(m) = models() else { return };
        for (keys, want) in [("koohii", "コーヒー"), ("keeki", "ケーキ"), ("biiru", "ビール"), ("deeta", "データ")] {
            let mut s = session(&m);
            type_keys(&mut s, keys);
            let list = s.shift_tap().candidates.expect("candidate window");
            assert!(list.items.iter().any(|i| i == want), "{keys}: {:?}", list.items);
        }
        // 고르면 ー로 확정된다
        let mut s = session(&m);
        type_keys(&mut s, "koohii");
        let mut r = s.shift_tap();
        for _ in 0..20 {
            if r.preedit_text() == "コーヒー" {
                break;
            }
            r = s.shift_tap();
        }
        assert_eq!(s.key(&key(VK_RETURN, false)).commit.as_deref(), Some("コーヒー"));
    }
}

