//! 판정 정확도와 학습 시뮬레이션 (Rust 판정기).
//!
//! 사용: cargo run --release -p engine --example accuracy -- <data.jsonl>... [--seg X] [--wrong X] [--recent X]
//! 데이터: 한 줄에 {"id", "keys", "gold": [[[언어, 길이], ...], ...]} (eval/evaluate.py와 같은 형식).
//! 개인 데이터(data/private)는 이 PC 안에서만 읽고, 결과는 집계 숫자만 찍는다.
//!
//! 재는 것
//! - 학습 없이: 토큰 오판율, 정답이 후보 몇 번째인가(MRR, 1위면 1)
//! - 학습하며(시간순): 맞으면 그대로 확정(1번), 틀리면 후보창에서 고쳤다고 보고(3번 + 원래 1위 감점).
//!   오판율, 고친 뒤 같은 입력을 또 틀린 횟수(반복), 처음 보는 입력이지만 그 구간을 전에 고친 적이 있는 오판(단어 안)
//! - 훈령식으로 바꿔 쓴 일본어 토큰의 오판율

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use engine::detector::{Detector, Form, History, Lang, Tune};
use engine::model::Models;
use serde::Deserialize;

#[derive(Deserialize)]
struct Row {
    #[serde(default)]
    id: String,
    keys: String,
    gold: Vec<Vec<(String, usize)>>,
}

fn lang(s: &str) -> Lang {
    match s {
        "ko" => Lang::Ko,
        "ja" => Lang::Ja,
        _ => Lang::En,
    }
}

fn kunrei(k: &str) -> String {
    let mut s = k.to_lowercase();
    for (a, b) in [
        ("sha", "sya"), ("shu", "syu"), ("sho", "syo"), ("cha", "tya"), ("chu", "tyu"), ("cho", "tyo"),
        ("shi", "si"), ("chi", "ti"), ("tsu", "tu"), ("fu", "hu"), ("ja", "zya"), ("ju", "zyu"), ("jo", "zyo"), ("ji", "zi"),
    ] {
        s = s.replace(a, b);
    }
    s
}

fn segments(keys: &str, form: &Form) -> Vec<(String, Lang)> {
    let cs: Vec<char> = keys.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    for &(l, n) in form {
        if i + n > cs.len() {
            break;
        }
        if n >= 3 {
            out.push((cs[i..i + n].iter().collect::<String>().to_lowercase(), l));
        }
        i += n;
    }
    out
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut files = Vec::new();
    let mut tune = Tune::default();
    let mut i = 0;
    while i < args.len() {
        let v = |j: usize| args.get(j).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
        match args[i].as_str() {
            "--seg" => {
                tune.seg = v(i + 1);
                i += 1;
            }
            "--wrong" => {
                tune.wrong = v(i + 1);
                i += 1;
            }
            "--recent" => {
                tune.recent = v(i + 1);
                i += 1;
            }
            f => files.push(f.to_string()),
        }
        i += 1;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let models = Models::load(&root.join("data/engine_model.json")).expect("model");
    println!("tune {tune:?}");
    for f in files {
        let mut rows: Vec<Row> =
            std::fs::read_to_string(&f).unwrap_or_default().lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        rows.sort_by_key(|r| r.id.parse::<u64>().unwrap_or(0)); // 트윗 id = 시간순

        // 학습 없이
        let mut det = Detector::new(&models, vec![Lang::En, Lang::Ko, Lang::Ja]);
        det.tune = tune;
        let (mut tok, mut err, mut rr) = (0usize, 0usize, 0.0f64);
        let (mut kr_tok, mut kr_err) = (0usize, 0usize);
        for r in &rows {
            let dec = det.decide(&r.keys, None);
            if dec.tokens.len() != r.gold.len() {
                continue;
            }
            for (g, t) in r.gold.iter().zip(&dec.tokens) {
                let gf: Form = g.iter().map(|(l, n)| (lang(l), *n)).collect();
                tok += 1;
                let mut forms: Vec<&Form> = vec![&t.chosen.form];
                for c in &t.ranked {
                    if !forms.contains(&&c.form) {
                        forms.push(&c.form);
                    }
                }
                match forms.iter().position(|f| **f == gf) {
                    Some(0) => rr += 1.0,
                    Some(k) => {
                        err += 1;
                        rr += 1.0 / (k + 1) as f64;
                    }
                    None => err += 1,
                }
                if gf.len() == 1 && gf[0].0 == Lang::Ja {
                    let k = kunrei(&t.keys);
                    if k != t.keys.to_lowercase() && k.chars().all(|c| c.is_ascii_lowercase()) {
                        if let [only] = det.decide(&k, None).tokens.as_slice() {
                            kr_tok += 1;
                            kr_err += (only.chosen.form != vec![(Lang::Ja, k.chars().count())]) as usize;
                        }
                    }
                }
            }
        }

        // 학습하며
        let hist = Arc::new(Mutex::new(History::default()));
        let mut det = Detector::new(&models, vec![Lang::En, Lang::Ko, Lang::Ja]);
        det.tune = tune;
        det.history = Some(hist.clone());
        let (mut ltok, mut lerr, mut repeat, mut inword) = (0usize, 0usize, 0usize, 0usize);
        let mut corrected: HashSet<(String, Form)> = HashSet::new();
        let mut seen_keys: HashSet<String> = HashSet::new();
        let mut corrected_segs: HashSet<(String, Lang)> = HashSet::new();
        for r in &rows {
            let dec = det.decide(&r.keys, None);
            if dec.tokens.len() != r.gold.len() {
                continue;
            }
            for (g, t) in r.gold.iter().zip(&dec.tokens) {
                let gf: Form = g.iter().map(|(l, n)| (lang(l), *n)).collect();
                ltok += 1;
                let low = t.keys.to_lowercase();
                let wrong = t.chosen.form != gf;
                if wrong {
                    lerr += 1;
                    if corrected.contains(&(low.clone(), gf.clone())) {
                        repeat += 1;
                    } else if !seen_keys.contains(&low) && segments(&t.keys, &gf).iter().any(|s| corrected_segs.contains(s)) {
                        inword += 1;
                    }
                }
                let mut h = hist.lock().unwrap();
                if wrong {
                    h.record_n(&t.keys, &gf, 3);
                    h.record_wrong(&t.keys, &t.chosen.form, 1);
                    corrected.insert((low.clone(), gf.clone()));
                    corrected_segs.extend(segments(&t.keys, &gf));
                } else {
                    h.record(&t.keys, &gf);
                }
                seen_keys.insert(low);
            }
        }

        println!(
            "{f}\n  no learning: tokens {tok} err {:.3}% MRR {:.4} | kunrei ja {kr_tok} err {:.2}%\n  learning:    err {:.3}% ({lerr}) repeat {repeat} in-word {inword}",
            100.0 * err as f64 / tok.max(1) as f64,
            rr / tok.max(1) as f64,
            100.0 * kr_err as f64 / kr_tok.max(1) as f64,
            100.0 * lerr as f64 / ltok.max(1) as f64,
        );
    }
}
