# 변환 후보 알고리즘 조사와 개선 계획 (2026-11-30)

사용자가 짚은 세 문제와 자료 조사, 지금 코드와의 차이, 고칠 방향. 아래 개선안은 모두 **제안**이며 아직 정하지 않았다.

1. 한국어·일본어·영어 판정이 부자연스럽다.
2. 한글 자모와 로마자가 섞인, 실제로 칠 일이 없는 후보가 후보창에 나온다.
3. 일본어 변환의 문절(분할 단위)을 나중에 바꿀 수 없다.

## 지금 구조 (요약)

| 부분 | 지금 방식 | 위치 |
| --- | --- | --- |
| 언어 판정 | 키 입력 4-gram + 단어 빈도(zipf) + 직전 언어 문맥 + 학습 기록을 고정 가중치로 더한 점수. 한 토큰 안은 격자(비터비)로 구간을 나눈다 | `engine/src/detector.rs` |
| 학습 | "친 키 전체 → 확정한 형태" 횟수, 보너스 `history × ln(1+횟수)`. 후보창에서 고른 것은 3번 (`PICK_WEIGHT`), 부분 변환 확정도 기록 | `engine/src/detector.rs`, `backend/src/session.rs` |
| 후보 목록 | 사전 → (영어+일본어) → 언어별 묶음(일본어 = 가나 + Mozc, 한국어 = 한글 + 한자, 영어) → 섞인 형태 최대 3개 → 깨진 한글 최대 2개 → 전각·기호 | `Session::candidate_list_for` |
| 부분 변환 | 보이는 결과를 언어 구간 / Mozc 문절로 처음에 한 번 나누고, ←/→는 포커스만 옮긴다. 경계는 바꿀 수 없다 | `Session::build_parts` |
| Mozc 문맥 | 영단어 바로 뒤 일본어만 `これ`를 앞에 붙여 변환 (`after_noun`). `mozc/src/lib.rs`에 `preceding_text` 필드가 있지만 백엔드는 쓰지 않는다 | `backend/src/session.rs`, `mozc/src/lib.rs` |

## 1. 언어 판정

### 자료

- **휴대폰 키보드용 언어 판정 엔진** ([arXiv 2101.03963](https://arxiv.org/pdf/2101.03963)): 글자 n-gram 모델이 언어별 확률을 내고, 별도의 **선택 모델**이 최종 언어를 고른다. 실시간으로 동작하고, 메시지 중간에 언어가 바뀌는 것을 따라가려고 최근 단어에 더 무게를 둔다. 우리 구조와 가장 가깝다.
- **단어 단위 판정** ([MSR India CRF, W14-3908](https://aclanthology.org/W14-3908.pdf), [혼용 처리 개요, arXiv 1610.02213](https://arxiv.org/pdf/1610.02213)): 혼용 문장은 단어마다 판정하되 앞뒤 단어를 함께 보는 모델(CRF)이 낫다. 공통 약점은 짧은 입력의 부족한 문맥이고, 한 언어 전용 판정기는 혼용에서 정확도가 떨어진다.
- **로마자 / 영어 구분** ([TypeAny, IJCNLP 2008](https://aclanthology.org/www.mt-archive.info/IJCNLP-2008-Ehara.pdf), [W11-3506](https://aclweb.org/anthology/W11-3506.pdf), [US6356866](https://patents.google.com/patent/US6356866)): 영어 단어 목록과 로마자 일본어 사전에 정확히 맞는가, 가나로 남김없이 바뀌는가를 함께 보고, 공백에서 판정을 새로 시작한다. 로마자와 영어 철자가 겹치는 것은 본질적인 모호함으로 다룬다.
- **한/영 판정** ([kokey](https://github.com/devslab-kr/kokey), [LayoutBuddy](https://github.com/eithanavrahamu-coder/language-autocorrect), [특허 7562007](https://image-ppubs.uspto.gov/dirsearch-public/print/downloadPdf/7562007), [특허 11880511](https://image-ppubs.uspto.gov/dirsearch-public/print/downloadPdf/11880511)): 한글이 온전한 음절로 조합되는지, 홀로 남는 모음 자모가 있는지가 핵심 신호. 한 특허는 단어 하나 또는 여러 개를 받아 언어 확률을 내는 모델에 사용자 습관을 온라인 학습한다.

학술 자료 중 한·영·일 혼용 입력기를 직접 다룬 것은 찾지 못했다. 위 방식을 우리 구조에 옮기는 방향이다.

### 제안

1. **평가부터**: `eval/`이 1위 정답률만 본다. 정답의 후보 순위(MRR), "고친 뒤 같은 입력을 또 틀린 횟수", 짧은 토큰(3글자 이하) 오류율을 더한다. 데이터는 지금처럼 PC 안의 개인 데이터만.
2. **선택 단계**: 고정 가중치 합 위에 최종 언어를 고르는 단계를 둔다. 입력: 최근 몇 단어의 언어, 앱별 언어 비율, 학습 기록, 구간별 점수 차.
3. **단어 안 학습**: 학습 기록을 구간 단위("키 → 언어")로도 남기고 격자 계산에서 구간마다 보너스. (`APIfmf`를 고친 것이 `SDKfmf`에도 반영)
4. **틀린 쪽 감점**: 후보창에서 바꿔 고르면 원래 1위 형태에 감점 기록. Ctrl+Delete(숨기기)도 같은 틀.
5. **최근성**: 횟수에 시간 감쇠, 마지막 선택에 작은 가산점.
6. **앱별 경향**: 앱마다 확정한 언어 비율을 기억해 약하게 반영 (카카오톡 → 한국어, 코드 편집기 → 영어).
7. **로마자 사전 확인 강화**: 가나로 남김없이 바뀌는가에 더해 일본어 단어 사전 정확 일치를 더 강하게.

큰 신경망 모델은 키당 수 ms 지연 예산과 배포 크기 때문에 지금은 권하지 않는다.

## 2. 칠 일이 없는 섞인 후보

### 원인 (코드)

`candidate_list_for`가 섞인 형태를 최대 3개, 깨진 한글 후보를 최대 2개 일부러 넣는다. `ariga새ㅕ`, `dkㄴ녕` 같은 후보가 여기서 나온다.

### 제안

섞인 형태는 **모든 구간이 그럴듯할 때만** 남긴다 (1번 자료의 기준을 거름망으로).

- 한국어 구간: 온전한 음절. 홀로 남는 자모는 표현용(`EXPRESSIVE_JAMO`: ㅋㅋ, ㅠㅠ 등)만.
- 영어 구간: 사전 단어(zipf 기준 이상)이거나 대문자 약어(`API`).
- 일본어 구간: 가나가 남김없이 만들어짐(leftover 0).

깨진 한글 후보는 기본으로 뺀다. 가장 작고 위험이 적은 개선이다.

## 3. 일본어 문절 경계

### 자료

- 일본어 IME는 변환 중 **Shift+←/→**로 지금 문절의 오른쪽 경계를 줄이고 늘린다. Mozc의 MS-IME 키 배열에 `Conversion  Shift Left  SegmentWidthShrink`, `Conversion  Shift Right  SegmentWidthExpand`가 있다 ([keymap.cc](https://code.googlesource.com/mozc/+/HEAD/src/session/internal/keymap.cc), [키 설정 예](https://gist.github.com/tejima/1efe574f1b40f2aacd8eb077382cde80), [옛 IME 설명서](https://www.openqnx.com/static/language_sup/vpim_en/app_b.html)).
- Mozc는 사용자가 바꾼 경계를 **학습**한다: `user_boundary_history_rewriter`가 기억해 두었다가 다음에 같은 읽기가 나오면 `ResizeSegment`로 경계를 다시 맞춘다 ([소스](https://code.googlesource.com/mozc/+/master/src/rewriter/user_boundary_history_rewriter.cc)).
- Mozc는 앞 문장(`preceding_text`)을 받아 변환에 쓴다 ([surrounding text 설계 문서](https://code.googlesource.com/mozc/+/HEAD/doc/design_doc/surrounding_text.md)).

### 제안

1. **경계 조정**: 부분 변환 중 일본어 부분에서 Shift+←/→를 Mozc 변환 세션에 키로 보내고(도우미의 `convert`·`select`처럼 KeyEvent), 바뀐 문절을 다시 읽어 부분을 새로 만든다. 그대로 Mozc로 확정하면 경계 학습도 따라온다.
   - 지금은 부분마다 Mozc 변환을 따로 다시 하므로, 일본어 구간 하나를 한 Mozc 변환 상태로 유지하는 구조로 바꿔야 한다.
   - 키: 일본어 IME와 같은 Shift+←/→ (지금 Shift 단독 탭은 후보창이라 겹치지 않는다).
2. **앞 문맥**: 직전에 확정한 일본어(같은 입력칸, 짧게)를 `preceding_text`로 넘긴다. `これ` 흉내는 그 뒤에 정리.

## 순서 (제안)

1. 섞인 후보 거름망 (2번)
2. 문절 경계 조정과 앞 문맥 (3번)
3. 평가 기준 → 단어 안 학습·틀린 쪽 감점 → 선택 단계·앱별 경향·최근성 (1번), 단계마다 평가 수치 비교

## 참고 자료

- [Language Detection Engine for Multilingual Texting on Mobile Devices (arXiv 2101.03963)](https://arxiv.org/pdf/2101.03963)
- [Word-level Language Identification using CRF (W14-3908)](https://aclanthology.org/W14-3908.pdf)
- [Challenges of Computational Processing of Code-Switching (arXiv 1610.02213)](https://arxiv.org/pdf/1610.02213)
- [TypeAny (IJCNLP 2008)](https://aclanthology.org/www.mt-archive.info/IJCNLP-2008-Ehara.pdf)
- [W11-3506](https://aclweb.org/anthology/W11-3506.pdf)
- [US6356866B1](https://patents.google.com/patent/US6356866)
- [kokey](https://github.com/devslab-kr/kokey), [language-autocorrect (LayoutBuddy)](https://github.com/eithanavrahamu-coder/language-autocorrect)
- [특허 7562007](https://image-ppubs.uspto.gov/dirsearch-public/print/downloadPdf/7562007), [특허 11880511](https://image-ppubs.uspto.gov/dirsearch-public/print/downloadPdf/11880511)
- Mozc: [keymap.cc](https://code.googlesource.com/mozc/+/HEAD/src/session/internal/keymap.cc), [user_boundary_history_rewriter.cc](https://code.googlesource.com/mozc/+/master/src/rewriter/user_boundary_history_rewriter.cc), [surrounding_text.md](https://code.googlesource.com/mozc/+/HEAD/doc/design_doc/surrounding_text.md)
- [Mozc 키 설정 예 (gist)](https://gist.github.com/tejima/1efe574f1b40f2aacd8eb077382cde80), [옛 IME 키 설명](https://www.openqnx.com/static/language_sup/vpim_en/app_b.html)
