# vendor/

read-only 서드파티 크레이트를 crates.io 대신 저장소에 두는 디렉터리다. 루트
크레이트와 `vendor/hwp`가 각각 path 의존성으로 가리킨다. `[patch.crates-io]`를
쓰지 않는 이유: patch는 이 저장소를 git 의존성으로 쓰는 소비자(conv
`hwpx_bridge`)에게 전파되지 않지만, path 의존성은 git 레포 안에 함께 실려
전파된다 — 패치본이 단일 출처를 유지한다.

## 왜 vendoring 하는가

이진 HWP(OLE) 파서인 `hwp` 0.2.0(hahnlee/hwp-rs)과 그 하위 의존성인 `cfb`
0.7.3(mdsteele/rust-cfb)은 업스트림이 2022-11 이후 갱신되지 않았고, 실제 한/글
문서에서 panic하거나 텍스트를 잃는 결함이 있다. 읽기 전용으로 쓰는 이 프로젝트의
요구에 맞게 최소 패치를 적용하기 위해 저장소에 둔다. 패치는 모두 소스 안에
`NOTE: (hwp-rs 패치)` / `NOTE: (hwp 패치)` 주석으로 표시했다.

## 패치 목록

### vendor/hwp (hwp 0.2.0, Apache-2.0)

1. `paragraph/char_list.rs` — 일반 컨트롤 문자(줄나눔 등, 2바이트)를 8글자
   단위로 가산하던 버그. 문단 중간 줄나눔 뒤의 텍스트가 잘렸다(1글자 단위가
   맞다). 문단 끝의 문단 나누기뿐인 문서에서는 겉으로 드러나지 않는다.
2. `record/mod.rs` + `paragraph/control/mod.rs` — 인용 문단 끝 표식(code 2)처럼
   컨트롤 레코드가 없는 확장 컨트롤에서 assert로 죽던 것. 레코드를 소비하지
   않고 되돌려 문단의 collect_children이 처리하게 한다.
3. `doc_info/style.rs` — 정의되지 않은 스타일 종류 값에서 unwrap panic하던 것.
   문단 스타일로 간주한다.
4. `paragraph/control/common_properties.rs` — 개체 공통 속성 레코드의 잔여
   바이트에서 assert로 죽던 것. 잔여 바이트를 버린다.
5. `paragraph/control/shape_object/picture.rs` — 그림 효과·추가정보 파싱이
   레코드 끝을 넘어 읽어 EOF panic하던 것. 본문 추출에 쓰이지 않아 파싱하지
   않는다(`additional_properties`는 항상 None).
6. `doc_info/border_fill.rs` — 잘린 테두리/채우기 레코드: 그러데이션 마지막
   옵션 바이트 부재, 단색 채우기 추가정보 부재 등으로 EOF panic하던 것. 선·
   채우기 정보는 텍스트 추출에 미사용이라 EOF와 정의 범위 밖 값에서 기본값으로
   채운다.
7. `paragraph/control/common_properties.rs` — 구버전(한/글 5.0.0.x) 문서가
   개체 공통 속성 레코드를 스펙보다 짧게 쓰는 사례. 개체 배치 메타데이터
   (offset/width/height/zorder/margin/instance_id/prevent_page_break/
   description)를 EOF 허용으로 읽는다.

### vendor/cfb (cfb 0.7.3, MIT)

8. `internal/alloc.rs` — FAT 섹터 표식 일관성 검사를 생략한다. 한/글이 만든
   일부 CFB는 검사를 통과하지 않지만 읽기에는 문제가 없고, 이 크레이트는
   쓰기에 쓰이지 않는다.

## 업그레이드 정책

업스트림이 갱신되면 패치를 재검토하고 vendoring을 해소한다. 이 디렉터리의 코드는
임의로 고치지 않는다 — 패치는 위 목록으로 국한한다.
