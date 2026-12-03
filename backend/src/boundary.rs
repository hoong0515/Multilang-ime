//! 일본어 문절 경계 학습 (`%LOCALAPPDATA%\multilang-ime\boundary.json`).
//!
//! 부분 변환에서 Shift+←/→로 문절 경계를 옮겨 확정하면, 그 일본어 구간(친 키)의 나눔을 기억했다가
//! 다음에 같은 키를 부분 변환할 때 Mozc의 나눔 대신 쓴다. 값은 부분마다의 키 길이(바이트).
//!
//! ```json
//! { "kyouhaisha": [4, 2, 4] }
//! ```

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

struct Store {
    path: Option<PathBuf>,
    map: HashMap<String, Vec<usize>>,
}

static STORE: LazyLock<Mutex<Store>> = LazyLock::new(|| Mutex::new(Store { path: None, map: HashMap::new() }));

/// 많아도 이만큼만 남긴다 (오래된 것부터가 아니라 아무것이나: 넘칠 일은 드물다).
const MAX_ENTRIES: usize = 5000;

pub fn init(path: PathBuf) {
    let map = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<HashMap<String, Vec<usize>>>(t.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default();
    if let Ok(mut s) = STORE.lock() {
        s.path = Some(path);
        s.map = map;
    }
}

/// 기억한 나눔 (키 길이 목록). 길이 합이 키 길이와 맞을 때만.
pub fn get(keys: &str) -> Option<Vec<usize>> {
    let k = keys.to_lowercase();
    let s = STORE.lock().ok()?;
    s.map.get(&k).filter(|v| v.iter().sum::<usize>() == k.len() && v.len() >= 2).cloned()
}

/// 나눔을 기억한다. lens가 한 덩어리뿐이면 지운다.
pub fn set(keys: &str, lens: &[usize]) {
    let k = keys.to_lowercase();
    let Ok(mut s) = STORE.lock() else { return };
    if lens.len() < 2 {
        if s.map.remove(&k).is_none() {
            return;
        }
    } else {
        if s.map.len() >= MAX_ENTRIES && !s.map.contains_key(&k) {
            return;
        }
        s.map.insert(k, lens.to_vec());
    }
    if let Some(p) = &s.path {
        if let Ok(text) = serde_json::to_string(&s.map) {
            let tmp = p.with_extension("tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, p);
            }
        }
    }
}

/// 학습 지우기 (설정 화면의 "학습 기록 지우기").
pub fn clear() {
    if let Ok(mut s) = STORE.lock() {
        s.map.clear();
        if let Some(p) = &s.path {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
pub fn reset_for_test() {
    if let Ok(mut s) = STORE.lock() {
        s.path = None;
        s.map.clear();
    }
}
