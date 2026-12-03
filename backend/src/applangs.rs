//! 앱별 언어 경향 (`%LOCALAPPDATA%\multilang-ime\app_langs.json`).
//!
//! 앱마다 확정한 언어 횟수를 세어, 그 앱에서 드물게 쓰는 언어로 시작하는 후보에 작은 벌점을 준다
//! (카카오톡에서는 한국어, 코드 편집기에서는 영어 쪽으로 애매한 짧은 단어가 기운다).
//! 가장 많이 쓴 언어는 0, 나머지는 APP_WEIGHT × ln((횟수+1)/(최다+1)). 확정이 APP_MIN번 쌓이기 전에는 쓰지 않는다.
//! 앱 데이터가 없어 개인 데이터로는 재지 못했다: 가중치를 작게 둔다.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use engine::detector::Lang;

const APP_WEIGHT: f64 = 0.5;
const APP_MIN: u32 = 50;
/// 파일에 쓰는 간격 (확정마다 쓰지 않는다)
const SAVE_EVERY: Duration = Duration::from_secs(30);

struct Store {
    path: Option<PathBuf>,
    map: HashMap<String, [u32; 3]>,
    saved: Option<Instant>,
}

static STORE: LazyLock<Mutex<Store>> = LazyLock::new(|| Mutex::new(Store { path: None, map: HashMap::new(), saved: None }));

fn idx(l: Lang) -> usize {
    match l {
        Lang::En => 0,
        Lang::Ko => 1,
        Lang::Ja => 2,
    }
}

pub fn init(path: PathBuf) {
    let map = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<HashMap<String, [u32; 3]>>(t.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default();
    if let Ok(mut s) = STORE.lock() {
        s.path = Some(path);
        s.map = map;
    }
}

fn save(s: &mut Store) {
    s.saved = Some(Instant::now());
    if let (Some(p), Ok(text)) = (&s.path, serde_json::to_string(&s.map)) {
        let tmp = p.with_extension("tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, p);
        }
    }
}

/// 앱에서 이 언어로 확정했다.
pub fn record(app: &str, lang: Lang) {
    if app.is_empty() {
        return;
    }
    let Ok(mut s) = STORE.lock() else { return };
    s.map.entry(app.to_lowercase()).or_default()[idx(lang)] += 1;
    if s.saved.is_none_or(|t| t.elapsed() >= SAVE_EVERY) {
        save(&mut s);
    }
}

/// 앱의 언어별 점수 보정 [en, ko, ja]. 기록이 적으면 None.
pub fn prior(app: &str) -> Option<[f64; 3]> {
    let s = STORE.lock().ok()?;
    let c = s.map.get(&app.to_lowercase())?;
    if c.iter().sum::<u32>() < APP_MIN {
        return None;
    }
    let max = *c.iter().max()? as f64;
    Some([0, 1, 2].map(|i| APP_WEIGHT * ((c[i] as f64 + 1.0) / (max + 1.0)).ln()))
}

/// 학습 지우기.
pub fn clear() {
    if let Ok(mut s) = STORE.lock() {
        s.map.clear();
        if let Some(p) = &s.path {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prior_after_enough_commits() {
        let app = "zz-test-app.exe";
        for _ in 0..40 {
            record(app, Lang::Ko);
        }
        assert!(prior(app).is_none());
        for _ in 0..10 {
            record(app, Lang::Ko);
        }
        record(app, Lang::En);
        let p = prior(app).expect("prior");
        assert_eq!(p[1], 0.0);
        assert!(p[0] < -1.0 && p[2] < p[0]);
    }
}
