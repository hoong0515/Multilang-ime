//! 언어 판정기 (ime_v0/detector.py 이식, 한국어·영어·일본어).
//!
//! 토큰(알파벳 덩어리)마다 후보(언어별 단일 + 토큰 안 언어 래티스)를 만들고,
//! 문장 전체는 언어가 바뀔 때 벌점을 주는 비터비로 고른다.
//! 일본어는 로마자를 가나로 바꾼 결과로 판정한다 (한자 변환은 백엔드가 Mozc에 맡긴다).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::hangul::compose;
use crate::romaji::parse;
use crate::model::{Models, Params};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    En,
    Ko,
    Ja,
}

impl Lang {
    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Ko => "ko",
            Lang::Ja => "ja",
        }
    }
}

const EXPRESSIVE_JAMO: &str = "ㅋㅎㅠㅜㄷㅇㄱㅅㅂㅈㄴㅊ";
const KO_SHIFT_KEYS: &str = "REQTWOP";
const KO_PARTICLES: &str = "을 를 이 가 은 는 의 에 에서 으로 로 와 과 도 만 까지 부터 이나 나 이랑 랑 하고 처럼 보다 한테 에게 께 \
이다 이고 이라 이라서 이라고 라고 인 인데 이면 면 이야 야 이에요 예요 입니다 같은 같이 쪽 용 적 적인 하다 하는 해서 했다 한 할 함 해 됨 된 되는";
const JA_PARTICLES: &str = "を が に で は の と も へ から まで より って です だ じゃ な っぽい する して した さん くん ちゃん \
とか みたい だけ しか でも では には とは のは を する すき がすき";
/// 영어 바로 뒤에 붙는 일본어 조사 (Folioの, LiDARを, illと, cmに)
const JA_EDGE: [&str; 15] = ["の", "を", "が", "は", "に", "で", "と", "も", "へ", "や", "から", "まで", "より", "って", "など"];
const JA_TAIL_EXTRA: [&str; 11] = ["には", "では", "とは", "への", "での", "からの", "までの", "にも", "へと", "とか", "なら"];
/// 이 빈도(zipf) 이상의 영어 단어는 영어로 시작하는 분할을 만들지 않는다 (She -> Sへ, into -> in|と 방지)
const EN_WORD_KEEP: f64 = 3.0;
/// 소문자 "영단어 + 일본어 조사…" 분할을 허용할 영단어의 최소 빈도 (zipf).
const EN_PARTICLE_WORD: f64 = 3.0;
// 이 분할에 가산점을 주면 (1~4) 패턴은 37~38/43으로 늘지만 일본어 문절 오류율이 1.72→1.75~2.03%로 나빠져 주지 않는다.
const LATTICE_K: usize = 3;
/// 다른 철자(ti·tu·si·zyo·li …)로 친 일본어를 표준 철자로 다시 매길 때 빼는 점수, 건너뛸 영어 단어 빈도(zipf).
/// 개인 데이터 측정 (2026-12-03): 훈령식으로 바꿔 쓴 일본어 토큰 오판 41.9% → 약 3%, 영어 오판 증가는 대부분
/// 원문에서 로마자로 적은 일본어(syaberenai 등).
const CANON_MARGIN: f64 = 2.0;
/// 섞인 후보의 영어 구간으로 인정할 최소 단어 빈도 (zipf).
const PLAUSIBLE_EN_ZIPF: f64 = 2.0;
const CANON_EN_KNOWN: f64 = 1.5;

pub type Form = Vec<(Lang, usize)>;

#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub lang: Option<Lang>, // None = 알파벳이 아닌 덩어리 (공백, 숫자, 기호)
    pub keys: String,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub form: Form,
    pub segments: Vec<Segment>,
    pub score: f64,
}

impl Candidate {
    pub fn start(&self) -> Lang {
        self.form[0].0
    }
    pub fn end(&self) -> Lang {
        self.form[self.form.len() - 1].0
    }
    pub fn text(&self) -> String {
        self.segments.iter().map(|s| s.text.as_str()).collect()
    }
}

#[derive(Clone, Debug)]
pub struct TokenResult {
    pub keys: String,
    pub ranked: Vec<Candidate>,
    pub chosen: Candidate,
}

impl TokenResult {
    pub fn margin(&self) -> f64 {
        if self.ranked.len() > 1 { self.ranked[0].score - self.ranked[1].score } else { f64::INFINITY }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Decision {
    pub segments: Vec<Segment>,
    pub tokens: Vec<TokenResult>,
}

impl Decision {
    pub fn text(&self) -> String {
        self.segments.iter().map(|s| s.text.as_str()).collect()
    }
}

/// 사용자 선택 기록 (대소문자를 구분해 기억, 대소문자만 다른 기록은 절반 반영).
/// - 입력 전체: "친 키 → 확정한 형태" 횟수와 마지막으로 고른 순번(최근성).
/// - 구간: 형태의 각 구간 "키 → 언어" 횟수 (단어 안 학습: APIfmf에서 고친 fmf가 SDKfmf에도 반영).
/// - 감점: 후보창에서 바꿔 고른 원래 1위 형태 (같은 실수 반복을 줄인다).
#[derive(Default)]
pub struct History {
    exact: HashMap<String, HashMap<Form, u32>>,
    folded: HashMap<String, HashMap<Form, u32>>,
    /// (키 소문자, 언어) → 횟수. exact에서 다시 만든다 (파일에 따로 두지 않는다).
    seg: HashMap<(String, Lang), u32>,
    /// 키 소문자 → (형태 → 감점 횟수)
    neg: HashMap<String, HashMap<Form, u32>>,
    /// 키 소문자 → (형태, 고른 순번): 마지막으로 고른 형태
    last: HashMap<String, (Form, u64)>,
    /// 기록할 때마다 하나씩 오르는 순번
    tick: u64,
}

/// 구간 학습에 쓰는 최소 구간 길이 (한두 글자 구간은 너무 흔해 학습하지 않는다).
const SEG_MIN: usize = 3;

#[derive(Serialize, Deserialize)]
struct HistoryFile {
    rows: Vec<(String, Form, u32)>,
    #[serde(default)]
    neg: Vec<(String, Form, u32)>,
    #[serde(default)]
    last: Vec<(String, Form, u64)>,
    #[serde(default)]
    tick: u64,
}

fn form_segments(keys: &str, form: &Form) -> Vec<(String, Lang)> {
    // 여러 언어가 섞인 형태의 구간만 (한 언어 토큰까지 구간으로 배우면 다른 토큰 안에 엉뚱한 분할이 생긴다)
    if form.len() < 2 {
        return Vec::new();
    }
    let cs: Vec<char> = keys.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    for &(l, n) in form {
        if i + n > cs.len() {
            return Vec::new();
        }
        if n >= SEG_MIN {
            out.push((cs[i..i + n].iter().collect::<String>().to_lowercase(), l));
        }
        i += n;
    }
    out
}

impl History {
    pub fn record(&mut self, keys: &str, form: &Form) {
        self.record_n(keys, form, 1);
    }

    /// n번 고른 것으로 기록한다 (후보창에서 직접 고른 확정은 그냥 확정보다 무겁게).
    pub fn record_n(&mut self, keys: &str, form: &Form, n: u32) {
        *self.exact.entry(keys.to_string()).or_default().entry(form.clone()).or_default() += n;
        *self.folded.entry(keys.to_lowercase()).or_default().entry(form.clone()).or_default() += n;
        for s in form_segments(keys, form) {
            *self.seg.entry(s).or_default() += n;
        }
        self.tick += 1;
        self.last.insert(keys.to_lowercase(), (form.clone(), self.tick));
    }

    /// 후보창에서 이 형태 대신 다른 것을 골랐다 (자동 판정이 틀림): 감점을 기록한다.
    pub fn record_wrong(&mut self, keys: &str, form: &Form, n: u32) {
        *self.neg.entry(keys.to_lowercase()).or_default().entry(form.clone()).or_default() += n;
    }

    pub fn count(&self, keys: &str, form: &Form) -> f64 {
        let ne = self.exact.get(keys).and_then(|m| m.get(form)).copied().unwrap_or(0) as f64;
        let nf = self.folded.get(&keys.to_lowercase()).and_then(|m| m.get(form)).copied().unwrap_or(0) as f64;
        ne + 0.5 * (nf - ne)
    }

    pub fn wrong(&self, keys: &str, form: &Form) -> f64 {
        self.neg.get(&keys.to_lowercase()).and_then(|m| m.get(form)).copied().unwrap_or(0) as f64
    }

    /// 이 키에서 마지막으로 고른 형태가 이것인가.
    pub fn is_last(&self, keys: &str, form: &Form) -> bool {
        self.last.get(&keys.to_lowercase()).is_some_and(|(f, _)| f == form)
    }

    /// 구간 "키 → 언어" 횟수와, 그 키를 다른 언어로 고른 횟수.
    pub fn seg_counts(&self, keys: &str, lang: Lang) -> (f64, f64) {
        if keys.chars().count() < SEG_MIN {
            return (0.0, 0.0);
        }
        let k = keys.to_lowercase();
        let mut this = 0.0;
        let mut other = 0.0;
        for l in [Lang::En, Lang::Ko, Lang::Ja] {
            let n = self.seg.get(&(k.clone(), l)).copied().unwrap_or(0) as f64;
            if l == lang {
                this += n;
            } else {
                other += n;
            }
        }
        (this, other)
    }

    /// 파일로 저장. 대소문자 무시 집계와 구간 집계는 읽을 때 다시 만든다.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let file = HistoryFile {
            rows: self.exact.iter().flat_map(|(k, m)| m.iter().map(move |(f, n)| (k.clone(), f.clone(), *n))).collect(),
            neg: self.neg.iter().flat_map(|(k, m)| m.iter().map(move |(f, n)| (k.clone(), f.clone(), *n))).collect(),
            last: self.last.iter().map(|(k, (f, t))| (k.clone(), f.clone(), *t)).collect(),
            tick: self.tick,
        };
        let text = serde_json::to_string(&file).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)
    }

    /// 읽기. 예전 형식([키, 형태, 횟수] 목록)도 읽는다.
    pub fn load(path: &Path) -> Self {
        let mut h = History::default();
        let Ok(text) = std::fs::read_to_string(path) else { return h };
        let file = match serde_json::from_str::<HistoryFile>(&text) {
            Ok(f) => f,
            Err(_) => match serde_json::from_str::<Vec<(String, Form, u32)>>(&text) {
                Ok(rows) => HistoryFile { rows, neg: Vec::new(), last: Vec::new(), tick: 0 },
                Err(_) => return h,
            },
        };
        for (k, f, n) in file.rows {
            *h.exact.entry(k.clone()).or_default().entry(f.clone()).or_default() += n;
            *h.folded.entry(k.to_lowercase()).or_default().entry(f.clone()).or_default() += n;
            for s in form_segments(&k, &f) {
                *h.seg.entry(s).or_default() += n;
            }
        }
        for (k, f, n) in file.neg {
            *h.neg.entry(k).or_default().entry(f).or_default() += n;
        }
        for (k, f, t) in file.last {
            h.last.insert(k, (f, t));
        }
        h.tick = file.tick;
        h
    }

    pub fn len(&self) -> usize {
        self.exact.values().map(|m| m.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.exact.is_empty()
    }
}

/// 여러 연결(앱)이 함께 쓰는 학습 기록.
pub type SharedHistory = Arc<Mutex<History>>;

pub struct Detector<'m> {
    m: &'m Models,
    p: Params,
    pub langs: Vec<Lang>,
    pub history: Option<SharedHistory>,
    memo: RefCell<HashMap<(Lang, String), f64>>,
    particles_ko: HashSet<&'static str>,
    particles_ja: HashSet<&'static str>,
    ja_tail: HashSet<&'static str>,
    ja_memo: RefCell<HashMap<String, f64>>,
    /// 언어 전환 벌점 배율. 직전 단어들이 같은 언어로 이어질수록 키운다 (set_language_run).
    switch_scale: f64,
    /// 글자 뒤의 '-'를 토큰 안에 둔다 (일본어 장음 ー: ko-hi- -> コーヒー). 평가와 맞추기 위해 기본은 끔.
    pub dash_in_tokens: bool,
    /// 학습 가중치 (examples/accuracy.rs로 잰다)
    pub tune: Tune,
    /// 앱별 언어 경향: 후보가 시작하는 언어에 더하는 점수 [en, ko, ja] (backend applangs)
    pub prior: Option<[f64; 3]>,
}

/// 학습 기록을 판정에 반영하는 가중치.
#[derive(Clone, Copy, Debug)]
pub struct Tune {
    /// 구간 학습 (단어 안): seg × (ln(1+이 언어) − ln(1+다른 언어))
    pub seg: f64,
    /// 감점: wrong × ln(1+바꿔 고른 횟수)
    pub wrong: f64,
    /// 이 키에서 마지막으로 고른 형태에 더하는 점수
    pub recent: f64,
}

impl Default for Tune {
    fn default() -> Self {
        Tune { seg: TUNE_SEG, wrong: TUNE_WRONG, recent: TUNE_RECENT }
    }
}

// 개인 데이터 학습 시뮬레이션 (examples/accuracy.rs, 2026-12-03, 구간 학습은 섞인 형태에서만):
//   없음(0,0,0): 한영 0.509% / 일 4.090%, 반복 155 / 28, 단어 안 55 / 147
//   (2,3,2):     한영 0.487% / 일 3.593%, 반복 105 / 17, 단어 안 32 / 100
pub const TUNE_SEG: f64 = 2.0;
pub const TUNE_WRONG: f64 = 3.0;
pub const TUNE_RECENT: f64 = 2.0;

/// 같은 언어가 이어진 단어 수에 따른 전환 벌점 가중치 (공개·트윗 데이터에서 0.3이 어느 셋도 나빠지지 않음).
pub const MOMENTUM: f64 = 0.3;

fn is_upper(s: &str) -> bool {
    // Python str.isupper(): 대소문자가 있는 글자가 하나 이상이고 모두 대문자
    s.chars().any(|c| c.is_ascii_alphabetic()) && !s.chars().any(|c| c.is_ascii_lowercase())
}

fn lower_after_caps(s: &str) -> bool {
    // [A-Z]{2,}[a-z]{3,}$
    let cs: Vec<char> = s.chars().collect();
    let mut i = cs.len();
    let mut lower = 0;
    while i > 0 && cs[i - 1].is_ascii_lowercase() {
        i -= 1;
        lower += 1;
    }
    let mut upper = 0;
    while i > 0 && cs[i - 1].is_ascii_uppercase() {
        i -= 1;
        upper += 1;
    }
    lower >= 3 && upper >= 2
}

impl<'m> Detector<'m> {
    pub fn new(m: &'m Models, langs: Vec<Lang>) -> Self {
        Self {
            m,
            p: m.params.clone(),
            langs,
            history: None,
            memo: RefCell::new(HashMap::new()),
            particles_ko: KO_PARTICLES.split_whitespace().collect(),
            particles_ja: JA_PARTICLES.split_whitespace().collect(),
            ja_tail: JA_PARTICLES.split_whitespace().chain(JA_TAIL_EXTRA).collect(),
            ja_memo: RefCell::new(HashMap::new()),
            switch_scale: 1.0,
            dash_in_tokens: false,
            tune: Tune::default(),
            prior: None,
        }
    }

    pub fn params(&self) -> &Params {
        &self.p
    }

    /// 여러 언어가 섞인 후보의 한 구간이 사람이 실제로 칠 법한가 (후보창에서 칠 일 없는 조합을 거를 때).
    /// - 한국어: 홀로 남은 자모가 없다 (ㅋㅋ·ㅠㅠ 같은 표현용 자모만 허용)
    /// - 영어: 사전에 있는 단어이거나 대문자 두 글자 이상 약어(API)
    /// - 일본어: 가나가 남김없이 만들어진다
    pub fn segment_plausible(&self, lang: Lang, keys: &str) -> bool {
        match lang {
            Lang::Ko => compose(keys).orphan_list.iter().all(|j| EXPRESSIVE_JAMO.contains(*j)),
            Lang::En => {
                let low = keys.to_lowercase();
                self.m.en_zipf.get(&low).copied().unwrap_or(0.0) >= PLAUSIBLE_EN_ZIPF || (is_upper(keys) && keys.chars().count() >= 2)
            }
            Lang::Ja => parse(keys).leftover == 0,
        }
    }

    /// 직전에 같은 언어로 확정한 단어 수(run)를 알려 준다. 길게 이어질수록 다른 언어로 바뀌기 어렵게 한다.
    pub fn set_language_run(&mut self, run: usize) {
        self.switch_scale = 1.0 + MOMENTUM * (run.saturating_sub(1).min(3) as f64);
    }

    fn memo_get(&self, lang: Lang, keys: &str) -> Option<f64> {
        self.memo.try_borrow().ok()?.get(&(lang, keys.to_string())).copied()
    }

    fn memo_put(&self, lang: Lang, keys: &str, v: f64) -> f64 {
        if let Ok(mut m) = self.memo.try_borrow_mut() {
            m.insert((lang, keys.to_string()), v);
        }
        v
    }

    fn score_en(&self, keys: &str) -> f64 {
        if let Some(v) = self.memo_get(Lang::En, keys) {
            return v;
        }
        let low = keys.to_lowercase();
        let mut s = self.m.en.logprob(&low);
        let z = self.m.en_zipf.get(&low).copied().unwrap_or(0.0);
        s += self.p.en_dict * (z - self.p.zipf_floor).max(0.0);
        if is_upper(keys) && (keys.chars().count() >= 2 || !KO_SHIFT_KEYS.contains(keys)) {
            s += self.p.caps_en;
        } else if lower_after_caps(keys) {
            s -= self.p.case_shape;
        }
        self.memo_put(Lang::En, keys, s)
    }

    fn score_ko(&self, keys: &str) -> f64 {
        if let Some(v) = self.memo_get(Lang::Ko, keys) {
            return v;
        }
        let mut s = self.m.ko.logprob(&keys.to_lowercase());
        let c = compose(keys);
        let expr = c.orphan_list.iter().filter(|j| EXPRESSIVE_JAMO.contains(**j)).count() as f64;
        s -= self.p.orphan * (c.orphans() as f64 - expr) + self.p.orphan_expr * expr;
        let noise = keys.chars().filter(|ch| ch.is_ascii_uppercase() && !KO_SHIFT_KEYS.contains(*ch)).count() as f64;
        s -= self.p.shift_noise * noise;
        let z = self.m.ko_zipf.get(&c.text).copied().unwrap_or(0.0);
        s += self.p.ko_dict * (z - self.p.zipf_floor).max(0.0);
        self.memo_put(Lang::Ko, keys, s)
    }

    fn score_ja(&self, keys: &str) -> f64 {
        if let Some(v) = self.memo_get(Lang::Ja, keys) {
            return v;
        }
        let Some(ja) = &self.m.ja else { return self.memo_put(Lang::Ja, keys, f64::NEG_INFINITY) };
        let lower = keys.to_lowercase();
        let mut s = ja.logprob(&lower);
        let r = parse(keys);
        // 같은 가나를 다른 철자로 친 입력 (ti·tu·si·zyo·li …): 모델이 학습한 표준 철자로도 매겨 더 나은 쪽.
        // 길이가 다르면 글자당 점수로 맞춘다 (chi는 ti보다 한 글자 길다).
        // 영어 사전에 있는 단어(time, site, in)는 건너뛴다. ん의 n/nn 차이만 있는 것은 같은 철자로 본다.
        if r.leftover == 0 && self.m.en_zipf.get(&lower).copied().unwrap_or(0.0) < CANON_EN_KNOWN {
            let canon = crate::romaji::to_romaji(&r.kana);
            if !canon.is_empty() && canon.replace("nn", "n") != lower.replace("nn", "n") {
                let scale = (lower.chars().count() + 1) as f64 / (canon.chars().count() + 1) as f64;
                s = s.max(ja.logprob(&canon) * scale - CANON_MARGIN);
            }
        }
        s -= self.p.ja_leftover * r.leftover as f64;
        s -= self.p.shift_noise * keys.chars().filter(|c| c.is_uppercase()).count() as f64;
        let z = self.ja_word_zipf(&r.kana);
        s += self.p.ja_dict * (z - self.p.zipf_floor).max(0.0);
        self.memo_put(Lang::Ja, keys, s)
    }

    /// 가나 읽기의 사전 빈도. 문절(단어 + 조사·조동사)도 잡도록 두 조각으로 나뉘는 경우까지 본다.
    fn ja_word_zipf(&self, kana: &str) -> f64 {
        if let Some(v) = self.ja_memo.try_borrow().ok().and_then(|m| m.get(kana).copied()) {
            return v;
        }
        let zd = &self.m.ja_zipf;
        let mut z = zd.get(kana).copied().unwrap_or(0.0);
        let cs: Vec<char> = kana.chars().collect();
        if cs.len() <= 12 {
            for i in 1..cs.len() {
                let a: String = cs[..i].iter().collect();
                let b: String = cs[i..].iter().collect();
                if let (Some(&za), Some(&zb)) = (zd.get(&a), zd.get(&b)) {
                    if za != 0.0 && zb != 0.0 {
                        z = z.max(za.min(zb) - 0.5);
                    }
                }
            }
        }
        if let Ok(mut m) = self.ja_memo.try_borrow_mut() {
            m.insert(kana.to_string(), z);
        }
        z
    }

    pub fn score(&self, lang: Lang, keys: &str) -> f64 {
        match lang {
            Lang::En => self.score_en(keys),
            Lang::Ko => self.score_ko(keys),
            Lang::Ja => self.score_ja(keys),
        }
    }

    pub fn render(lang: Lang, keys: &str) -> String {
        match lang {
            Lang::Ko => compose(keys).text,
            Lang::Ja => parse(keys).kana,
            Lang::En => keys.to_string(),
        }
    }

    fn suffix(&self, lang: Lang, keys: &str) -> f64 {
        let mut s = self.score(lang, keys);
        let r = Self::render(lang, keys);
        let is_particle = match lang {
            Lang::Ko => self.particles_ko.contains(r.as_str()),
            Lang::Ja => self.particles_ja.contains(r.as_str()),
            Lang::En => false,
        };
        if is_particle {
            s += self.p.particle;
        }
        s
    }

    fn en_entry(keys: &[char], j: usize, prev: Lang) -> bool {
        if prev == Lang::Ko {
            return keys[j].is_ascii_uppercase();
        }
        keys[j..(j + 4).min(keys.len())].iter().any(|c| c.is_ascii_uppercase())
    }

    fn lattice(&self, keys: &str, start: Lang) -> Vec<(f64, Vec<(Lang, usize, usize)>)> {
        type Path = Vec<(Lang, usize, usize)>;
        let cs: Vec<char> = keys.chars().collect();
        let n = cs.len();
        let ms = self.p.min_split;
        // best[k] = 언어별 경로 목록 (삽입 순서 유지: Python dict와 같은 동점 처리)
        let mut best: Vec<Vec<(Lang, Vec<(f64, Path)>)>> = vec![Vec::new(); n + 1];
        let upper: Vec<bool> = cs.iter().map(|c| c.is_ascii_uppercase()).collect();
        let entry = |l: Lang, j: usize| -> bool { j == n || Self::en_entry(&cs, j, l) };
        let has_ko = self.langs.contains(&Lang::Ko);
        let has_ja = self.langs.contains(&Lang::Ja);

        let push = |best: &mut Vec<Vec<(Lang, Vec<(f64, Path)>)>>, k: usize, lang: Lang, v: f64, path: Path| {
            let slot = match best[k].iter().position(|(l, _)| *l == lang) {
                Some(i) => i,
                None => {
                    best[k].push((lang, Vec::new()));
                    best[k].len() - 1
                }
            };
            let lst = &mut best[k][slot].1;
            lst.push((v, path));
            lst.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
            lst.truncate(LATTICE_K);
        };
        let min_len = |lang: Lang| if lang == Lang::En { ms } else { ms.max(2) };
        // 흔한 영단어 + 일본어 조사로 시작해 가나로 남김없이 풀리는 나머지 (mailwookutta, zoomdekaigi…)
        let en_particle = |i: usize, j: usize| -> bool {
            if !has_ja || j - i < 2 || j >= n {
                return false;
            }
            let word = keys_slice(&cs, i, j).to_lowercase();
            if self.m.en_zipf.get(&word).copied().unwrap_or(0.0) < EN_PARTICLE_WORD {
                return false;
            }
            let rest = keys_slice(&cs, j, n);
            let p = crate::romaji::parse(&rest);
            p.leftover == 0 && JA_EDGE.iter().any(|e| p.kana.starts_with(e))
        };
        let may_end = |lang: Lang, i: usize, j: usize| -> bool {
            if j == n {
                return true;
            }
            if lang != Lang::En {
                return entry(lang, j);
            }
            if upper[i..j].iter().any(|&u| u) {
                return true;
            }
            (has_ko && n - j <= self.p.lower_suffix_max) || (has_ja && n - j <= 8) || en_particle(i, j)
        };

        // 토큰 전체가 흔한 영어 단어면 영어로 시작하는 분할을 만들지 않는다
        if start == Lang::En && self.m.en_zipf.get(&keys.to_lowercase()).copied().unwrap_or(0.0) >= EN_WORD_KEEP {
            return Vec::new();
        }
        for j in min_len(start)..=n {
            if may_end(start, 0, j) {
                let k0 = keys_slice(&cs, 0, j);
                // 토큰 전체(j == n)는 입력 전체 학습이 따로 맞추므로 구간 학습은 나뉜 구간에만
                let bonus = if j < n { self.seg_bonus(start, &k0) } else { 0.0 };
                let s = self.score(start, &k0) + bonus;
                push(&mut best, j, start, s, vec![(start, 0, j)]);
            }
        }
        if n >= ms {
            for j in ms..=(n - ms) {
                let snapshot: Vec<(Lang, Vec<(f64, Path)>)> = best[j].clone();
                for (l, lst) in snapshot {
                    for (sc, path) in lst {
                        for &l2 in &self.langs {
                            if l2 == l || matches!((l, l2), (Lang::Ko, Lang::Ja) | (Lang::Ja, Lang::Ko)) {
                                continue;
                            }
                            if l2 == Lang::En && !entry(l, j) {
                                continue;
                            }
                            let mut ks: Vec<usize> = ((j + min_len(l2))..=n).collect();
                            let mut extra = 0.0;
                            let seg_start = path[path.len() - 1].1;
                            if l == Lang::En && !upper[seg_start..j].iter().any(|&u| u) {
                                if l2 == Lang::Ko && n - j <= self.p.lower_suffix_max {
                                    // 소문자 영어 + 한국어 어미 (vga카드로는)
                                } else if l2 == Lang::Ja
                                    && (self.ja_tail.contains(Self::render(Lang::Ja, &keys_slice(&cs, j, n)).as_str())
                                        || en_particle(seg_start, j))
                                {
                                    // 소문자 영어 + 일본어 조사 (illと, cmに, mailをおくった)
                                } else {
                                    continue;
                                }
                                ks = vec![n];
                                extra = self.p.lower_en_split;
                            }
                            for k in ks {
                                if !may_end(l2, j, k) {
                                    continue;
                                }
                                let seg = keys_slice(&cs, j, k);
                                let mut v = sc + self.suffix(l2, &seg) + self.seg_bonus(l2, &seg) - self.p.split - extra;
                                if l2 == Lang::Ja && l == Lang::En {
                                    let kana = Self::render(Lang::Ja, &seg);
                                    if JA_EDGE.iter().any(|e| kana.starts_with(e)) {
                                        v += self.p.ja_edge;
                                    }
                                }
                                let mut p2 = path.clone();
                                p2.push((l2, j, k));
                                push(&mut best, k, l2, v, p2);
                            }
                        }
                    }
                }
            }
        }
        best.swap_remove(n).into_iter().flat_map(|(_, lst)| lst).collect()
    }

    pub fn candidates(&self, keys: &str) -> Vec<Candidate> {
        let cs: Vec<char> = keys.chars().collect();
        let n = cs.len();
        let mut out: Vec<Candidate> = self
            .langs
            .iter()
            .map(|&l| Candidate {
                form: vec![(l, n)],
                segments: vec![Segment { lang: Some(l), keys: keys.to_string(), text: Self::render(l, keys) }],
                score: self.score(l, keys),
            })
            .collect();
        if n >= 2 * self.p.min_split {
            let mut seen: Vec<Form> = out.iter().map(|c| c.form.clone()).collect();
            for &start in &self.langs {
                for (sc, path) in self.lattice(keys, start) {
                    let form: Form = path.iter().map(|&(l, i, j)| (l, j - i)).collect();
                    if path.len() < 2 || seen.contains(&form) {
                        continue;
                    }
                    seen.push(form.clone());
                    let segments = path
                        .iter()
                        .map(|&(l, i, j)| {
                            let k = keys_slice(&cs, i, j);
                            Segment { lang: Some(l), text: Self::render(l, &k), keys: k }
                        })
                        .collect();
                    out.push(Candidate { form, segments, score: sc });
                }
            }
        }
        if let Some(h) = self.history.as_ref().and_then(|h| h.lock().ok()) {
            for c in &mut out {
                let cnt = h.count(keys, &c.form);
                if cnt > 0.0 {
                    c.score += self.p.history * cnt.ln_1p();
                }
                // 후보창에서 바꿔 고른 원래 형태는 감점, 마지막으로 고른 형태는 조금 더
                let wrong = h.wrong(keys, &c.form);
                if wrong > 0.0 {
                    c.score -= self.tune.wrong * wrong.ln_1p();
                }
                if self.tune.recent != 0.0 && h.is_last(keys, &c.form) {
                    c.score += self.tune.recent;
                }
            }
        }
        out
    }

    /// 단어 안 학습: 구간 "키 → 언어"를 전에 이 언어로 고른 만큼 더하고, 다른 언어로 고른 만큼 뺀다.
    fn seg_bonus(&self, lang: Lang, keys: &str) -> f64 {
        if self.tune.seg == 0.0 {
            return 0.0;
        }
        let Some(h) = self.history.as_ref().and_then(|h| h.lock().ok()) else { return 0.0 };
        let (this, other) = h.seg_counts(keys, lang);
        if this == 0.0 && other == 0.0 {
            return 0.0;
        }
        self.tune.seg * (this.ln_1p() - other.ln_1p())
    }

    fn ctx(&self, c: &Candidate, prev: Option<Lang>) -> f64 {
        let app = self
            .prior
            .map(|p| {
                p[match c.start() {
                    Lang::En => 0,
                    Lang::Ko => 1,
                    Lang::Ja => 2,
                }]
            })
            .unwrap_or(0.0);
        self.ctx_switch(c, prev) + app
    }

    fn ctx_switch(&self, c: &Candidate, prev: Option<Lang>) -> f64 {
        let Some(prev) = prev else { return c.score };
        if prev == c.start() {
            return c.score;
        }
        let mut pen = self.p.switch * self.switch_scale;
        let first = &c.segments[0].keys;
        if first.chars().count() <= 4 && !is_upper(first) {
            pen += self.p.short_switch;
        }
        if matches!((prev, c.start()), (Lang::Ko, Lang::Ja) | (Lang::Ja, Lang::Ko)) {
            pen += self.p.switch_cjk;
        }
        c.score - pen
    }

    pub fn decide(&self, keys: &str, prev_lang: Option<Lang>) -> Decision {
        enum Item {
            Other(String),
            Cand(usize, usize), // (토큰 번호, 후보 번호)
        }
        let toks = if self.dash_in_tokens { tokenize_with_dash(keys) } else { tokenize(keys) };
        let mut states: Vec<(Option<Lang>, f64, Vec<Item>)> = vec![(prev_lang, 0.0, Vec::new())];
        let mut cand_cache: Vec<Vec<Candidate>> = Vec::new();
        for t in toks {
            if !t.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
                for st in &mut states {
                    st.2.push(Item::Other(t.clone()));
                }
                continue;
            }
            let cands = self.candidates(&t);
            let ti = cand_cache.len();
            let mut new: Vec<(Option<Lang>, f64, usize, usize)> = Vec::new(); // (끝 언어, 점수, 상태 번호, 후보 번호)
            for (ci, c) in cands.iter().enumerate() {
                for (si, (l, acc, _)) in states.iter().enumerate() {
                    let tot = acc + self.ctx(c, *l);
                    let end = Some(c.end());
                    match new.iter_mut().find(|x| x.0 == end) {
                        Some(x) => {
                            if tot > x.1 {
                                *x = (end, tot, si, ci);
                            }
                        }
                        None => new.push((end, tot, si, ci)),
                    }
                }
            }
            let mut next = Vec::with_capacity(new.len());
            for (end, tot, si, ci) in new {
                let mut hist: Vec<Item> = Vec::with_capacity(states[si].2.len() + 1);
                for it in &states[si].2 {
                    hist.push(match it {
                        Item::Other(s) => Item::Other(s.clone()),
                        Item::Cand(a, b) => Item::Cand(*a, *b),
                    });
                }
                hist.push(Item::Cand(ti, ci));
                next.push((end, tot, hist));
            }
            cand_cache.push(cands);
            states = next;
        }
        // Python max(): 같은 점수면 먼저 나온 것
        let mut best_i = 0;
        for (i, st) in states.iter().enumerate() {
            if st.1 > states[best_i].1 {
                best_i = i;
            }
        }
        let best = std::mem::take(&mut states[best_i].2);

        let mut dec = Decision::default();
        let mut prev = prev_lang;
        for item in best {
            match item {
                Item::Other(s) => dec.segments.push(Segment { lang: None, keys: s.clone(), text: s }),
                Item::Cand(ti, ci) => {
                    let cands = &cand_cache[ti];
                    let chosen = cands[ci].clone();
                    let mut ranked: Vec<Candidate> = cands
                        .iter()
                        .map(|c| Candidate { form: c.form.clone(), segments: c.segments.clone(), score: self.ctx(c, prev) })
                        .collect();
                    ranked.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
                    let keys: String = chosen.segments.iter().map(|s| s.keys.as_str()).collect();
                    dec.segments.extend(chosen.segments.iter().cloned());
                    prev = Some(chosen.end());
                    dec.tokens.push(TokenResult { keys, ranked, chosen });
                }
            }
        }
        dec
    }
}

fn keys_slice(cs: &[char], i: usize, j: usize) -> String {
    cs[i..j].iter().collect()
}

/// tokenize와 같되, 글자 바로 뒤에 오는 '-'는 알파벳 덩어리에 포함한다 (ko-hi-).
pub fn tokenize_with_dash(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_alpha: Option<bool> = None;
    for ch in s.chars() {
        let a = ch.is_ascii_alphabetic() || (ch == '-' && cur_alpha == Some(true));
        if cur_alpha.is_some_and(|x| x != a) {
            out.push(std::mem::take(&mut cur));
        }
        cur.push(ch);
        cur_alpha = Some(a);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// 알파벳 덩어리와 그 외 덩어리로 나눈다 ([A-Za-z]+|[^A-Za-z]+).
pub fn tokenize(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_alpha: Option<bool> = None;
    for ch in s.chars() {
        let a = ch.is_ascii_alphabetic();
        if cur_alpha.is_some_and(|x| x != a) {
            out.push(std::mem::take(&mut cur));
        }
        cur.push(ch);
        cur_alpha = Some(a);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models() -> Option<Models> {
        Models::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../data/engine_model.json")).ok()
    }

    #[test]
    fn history_file_old_and_new_format() {
        let dir = std::env::temp_dir();
        let old = dir.join(format!("ml-hist-old-{}.json", std::process::id()));
        std::fs::write(&old, r#"[["APIfmf",[["en",3],["ko",3]],2]]"#).unwrap();
        let mut h = History::load(&old);
        assert_eq!(h.count("APIfmf", &vec![(Lang::En, 3), (Lang::Ko, 3)]), 2.0);
        assert_eq!(h.seg_counts("fmf", Lang::Ko), (2.0, 0.0));
        // 새 형식으로 저장하고 다시 읽으면 감점·최근성도 남는다
        h.record("APIfmf", &vec![(Lang::En, 3), (Lang::Ko, 3)]);
        h.record_wrong("APIfmf", &vec![(Lang::En, 6)], 1);
        h.save(&old).unwrap();
        let h2 = History::load(&old);
        assert_eq!(h2.wrong("apifmf", &vec![(Lang::En, 6)]), 1.0);
        assert!(h2.is_last("APIfmf", &vec![(Lang::En, 3), (Lang::Ko, 3)]));
        let _ = std::fs::remove_file(&old);
    }

    #[test]
    fn segments_only_from_mixed_forms() {
        let mut h = History::default();
        h.record("hello", &vec![(Lang::En, 5)]);
        assert_eq!(h.seg_counts("hello", Lang::En), (0.0, 0.0));
        h.record("APIfmf", &vec![(Lang::En, 3), (Lang::Ko, 3)]);
        assert_eq!(h.seg_counts("FMF", Lang::Ko), (1.0, 0.0));
        assert_eq!(h.seg_counts("fmf", Lang::En), (0.0, 1.0));
    }

    #[test]
    fn learned_segment_helps_new_token_and_wrong_pick_is_penalized() {
        let Some(m) = models() else { return };
        let hist = Arc::new(Mutex::new(History::default()));
        let mut det = Detector::new(&m, vec![Lang::En, Lang::Ko, Lang::Ja]);
        det.history = Some(hist.clone());
        let score_of = |det: &Detector, keys: &str, form: &Form| det.candidates(keys).iter().find(|c| c.form == *form).map(|c| c.score);
        let mixed: Form = vec![(Lang::En, 3), (Lang::Ko, 3)];
        let before = score_of(&det, "SDKfmf", &mixed).expect("mixed candidate");
        hist.lock().unwrap().record_n("APIfmf", &mixed, 3);
        let after = score_of(&det, "SDKfmf", &mixed).expect("mixed candidate");
        assert!(after > before, "in-word learning should raise SDK|fmf: {before} -> {after}");
        // 감점: 바꿔 고른 원래 형태의 점수가 내려간다
        let en: Form = vec![(Lang::En, 6)];
        let b = score_of(&det, "SDKfmf", &en).expect("en");
        hist.lock().unwrap().record_wrong("SDKfmf", &en, 1);
        let a = score_of(&det, "SDKfmf", &en).expect("en");
        assert!(a < b);
    }
}
