//! HWP 3.0(한/글 3.0~97, OLE가 아닌 단일 스트림 포맷) 파서 어댑터.
//!
//! 레퍼런스: 한컴 「한글 문서 파일 구조 3.0 / HWPML」 1부. 문단·컨트롤의 읽기
//! 순서는 LibreOffice hwpfilter(`hpara.cxx`/`hwpread.cxx`)와 hwarang 0.5.1
//! (MIT, <https://github.com/teammilestone/hwarang> `src/hwp30/`)이 실물 문서로
//! 검증한 순서를 따른다. hchar(2바이트 내부 코드)→유니코드 변환은 hwarang의
//! 구현을 `hchar.rs`/`tables.rs`/`hnc_table.rs`로 벤더링해 쓴다(MIT, 각 파일
//! 머리의 출처 표기 유지).
//!
//! 승격 규칙은 이진 HWP 5.0 어댑터(`hwp.rs`)와 같다 — 파서가 내놓는 계약은
//! "섹션 HWPML 트리 + 윗첨자 charPr"이고, 구조 복원(헤딩·불릿·표 직렬화)은
//! 공용 파이프라인이 텍스트 패턴으로 수행한다.
//! - 문단 = hp:p, 텍스트 run = hp:run > hp:t. CR(13)이 문단 경계라 줄나눔
//!   요소는 없다.
//! - 탭(9)·하이픈(24)·묶음/고정폭 빈칸(30/31)·날짜 코드(8)·글자겹침(23)은
//!   본문에 보이는 텍스트로 옮긴다.
//! - 표/텍스트박스(10, 박스 종류 0/1)는 그 자리의 hp:tbl로 승격한다. 셀의
//!   물리 좌표(x, y, w, h)로 행·열·병합을 계산한다 — 줄/칸 일련번호는 내장
//!   시트용이라 구형 문서에서 0으로만 채워진다. 캡션 문단 리스트는 표 뒤
//!   run 텍스트로 옮긴다.
//! - 머리말/꼬리말(16)·각주/미주(17)·숨은설명(15)·필드(5) 등 본문 밖 내용은
//!   HWP 5.0 경로와 같이 스트림만 소비하고 버린다.

use std::cell::RefCell;
use std::rc::Rc;

use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;

use crate::shared::error::{AppError, Result};
use crate::shared::xmltree::{append_child, Element, NodeRef, HP};

use super::adapter::{DocumentFormat, DocumentModel, DocumentParser};

mod hchar;
mod hnc_table;
mod tables;

use hchar::append_hchar;

/// HWP 3.0 파일 시그니처(파일 인식 정보, 30바이트).
pub const V30_SIGNATURE: &[u8; 30] = b"HWP Document File V3.00 \x1a\x01\x02\x03\x04\x05";

/// 문단 정보의 영역 크기 상수(바이트).
const CSHAPE_LEN: usize = 31;
const PSHAPE_LEN: usize = 187;
const LINE_INFO_LEN: usize = 14;
const CELL_LEN: usize = 27;

/// 컨트롤 문자별 hchar 단위 크기(LibreOffice `HBox::WSize`). 문단 정보의
/// 글자 수가 컨트롤을 이 단위로 세므로 문자 스트림 인덱스 진행에 쓴다.
const WSIZE: [usize; 32] = [
    1, 4, 4, 4, 4, 4, 4, 42, //
    48, 4, 4, 4, 4, 1, 4, 4, //
    4, 4, 4, 4, 4, 4, 12, 5, //
    3, 3, 123, 4, 32, 4, 2, 2,
];

/// 문단 끝 특수 문자(CR).
const CH_END_PARA: u16 = 13;

/// 표 셀 재귀 승격 상한(hwp.rs의 MAX_TABLE_DEPTH와 동일 값). 이보다 깊은
/// 중첩 표는 경고와 함께 버린다.
const MAX_TABLE_DEPTH: usize = 8;

/// 문단 리스트 재귀 한도(표 셀·캡션). 손상 파일의 무한 재귀 방어.
const MAX_DEPTH: usize = 64;

pub struct Hwp3Parser;

impl DocumentParser for Hwp3Parser {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Hwp3
    }

    fn read(&self, bytes: &[u8], _label: &str) -> Result<DocumentModel> {
        read_document(bytes)
    }
}

// ---------------------------------------------------------------------------
// 문서 읽기
// ---------------------------------------------------------------------------

/// 서명 → 문서 정보 → 문서 요약/정보 블록 스킵 → 압축 해제 → 글꼴/스타일
/// 스킵 → 문단 리스트 승격.
fn read_document(bytes: &[u8]) -> Result<DocumentModel> {
    let mut cur = Cursor::new(bytes);
    let sig = cur.take(30)?;
    if sig != V30_SIGNATURE {
        return Err(AppError(
            "not a HWP 3.0 document (signature mismatch)".into(),
        ));
    }
    let info = cur.take(128)?;
    let encrypted = u16::from_le_bytes([info[96], info[97]]);
    if encrypted != 0 {
        return Err(AppError(
            "encrypted HWP 3.0 documents are not supported".into(),
        ));
    }
    let compressed = info[124] != 0;
    let info_block_len = u16::from_le_bytes([info[126], info[127]]) as usize;

    // 문서 요약(9개 필드 × 56 hchar)과 정보 블록은 압축 영역 밖에 있다.
    cur.skip(9 * 56 * 2)?;
    cur.skip(info_block_len)?;

    // 정보 블록 이후부터(raw deflate, zlib 헤더 없음) 압축 영역.
    let decompressed;
    let body: &[u8] = if compressed {
        decompressed = inflate_raw(cur.rest())?;
        &decompressed
    } else {
        cur.rest()
    };

    let mut body_cur = Cursor::new(body);
    skip_fonts(&mut body_cur)?;
    skip_styles(&mut body_cur)?;

    let mut ctx = Hwp3Context::default();
    let root = el("hs");
    if let Err(e) = read_para_list(&mut body_cur, &root, &mut ctx, 0) {
        // 비정형/손상 파일: 이미 승격한 문단이 있으면 부분 결과를 내고 경고를
        // 남긴다. 아무것도 못 읽었으면 오류 그대로.
        if root.borrow().children.is_empty() {
            return Err(e);
        }
        ctx.warnings.push(format!("stopped early: {}", e.0));
    }

    Ok(DocumentModel {
        format: DocumentFormat::Hwp3,
        sections: vec![root],
        superscripts: Default::default(),
        warnings: ctx.warnings,
    })
}

/// raw deflate 스트림 해제. 잘린 스트림은 해제된 부분까지 사용한다.
fn inflate_raw(data: &[u8]) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut dec = DeflateDecoder::new(data);
    let mut out = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match dec.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) => {
                if out.is_empty() {
                    return Err(AppError(format!("cannot decompress HWP 3.0 body: {e}")));
                }
                break;
            }
        }
    }
    Ok(out)
}

/// 언어별 글꼴 목록 스킵: 언어 7종 × (개수 u16 + 개수 × 40바이트 이름).
fn skip_fonts(cur: &mut Cursor) -> Result<()> {
    for _ in 0..7 {
        let n = cur.read_u16()?;
        if n == 0 || n >= 256 {
            return Err(invalid(format!("invalid font count: {n}")));
        }
        cur.skip(n as usize * 40)?;
    }
    Ok(())
}

/// 스타일 목록 스킵: 개수 u16 + 개수 × 238바이트(이름 20 + 글자모양 31 +
/// 문단모양 187). 개수가 비정상이면 스타일이 없는 문서로 간주하고 건너뛴다.
fn skip_styles(cur: &mut Cursor) -> Result<()> {
    let n = cur.read_u16()?;
    if n == 0 || n >= 0x8000 {
        return Ok(());
    }
    cur.skip(n as usize * 238)
}

// ---------------------------------------------------------------------------
// 문단 리스트
// ---------------------------------------------------------------------------

/// 파서가 쌓는 문서 단위 상태.
#[derive(Default)]
struct Hwp3Context {
    warnings: Vec<String>,
}

/// 문단 리스트: 글자 수 0 문단(종결자)이 나올 때까지 반복해 hp:p로 승격한다.
fn read_para_list(
    cur: &mut Cursor,
    root: &NodeRef,
    ctx: &mut Hwp3Context,
    depth: usize,
) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(invalid("paragraph nesting too deep".into()));
    }
    loop {
        // 최상위 리스트는 스트림 끝(뒤따르는 부가 태그 없음)으로도 끝난다.
        if depth == 0 && cur.is_eof() {
            return Ok(());
        }
        if !read_para(cur, root, ctx, depth)? {
            return Ok(());
        }
    }
}

/// 문단 하나를 읽어 승격한다. 반환값 false = 리스트 종결(글자 수 0).
fn read_para(
    cur: &mut Cursor,
    root: &NodeRef,
    ctx: &mut Hwp3Context,
    depth: usize,
) -> Result<bool> {
    let reuse_shape = cur.read_u8()?;
    let nch = cur.read_u16()? as usize;
    let nline = cur.read_u16()? as usize;
    let contain_cshape = cur.read_u8()?;
    cur.read_u8()?; // 기타 플래그
    cur.read_u32()?; // 특수 문자 플래그
    cur.read_u8()?; // 스타일 인덱스

    cur.skip(CSHAPE_LEN)?; // 대표 글자 모양
    if nch > 0 && reuse_shape == 0 {
        cur.skip(PSHAPE_LEN)?; // 문단 모양
    }
    cur.skip(nline * LINE_INFO_LEN)?; // 줄 정보

    if contain_cshape != 0 {
        // 글자별 글자 모양: 플래그가 1이면 앞 글자와 같고, 이외에는 31바이트
        // 본체가 뒤따른다(레퍼런스 §4.3).
        for _ in 0..nch {
            if cur.read_u8()? != 1 {
                cur.skip(CSHAPE_LEN)?;
            }
        }
    }

    if nch == 0 {
        return Ok(false);
    }

    let p = el("p");
    let mut buf = String::new();
    let mut ii = 0usize;
    while ii < nch {
        let hh = cur.read_u16()?;
        if hh == CH_END_PARA {
            break;
        }
        if hh > 31 {
            append_hchar(hh, &mut buf);
            ii += 1;
            continue;
        }
        ii += WSIZE[hh as usize];
        read_control(cur, hh, &p, &mut buf, ctx, depth)?;
    }
    flush_run(&p, &mut buf);
    if !p.borrow().children.is_empty() {
        append_child(root, p);
    }
    Ok(true)
}

/// 누적 텍스트를 하나의 run으로 내보낸다(hwp.rs의 flush_run과 동일 계약).
fn flush_run(p: &NodeRef, buf: &mut String) {
    if buf.is_empty() {
        return;
    }
    let run = el("run");
    let t = el("t");
    t.borrow_mut().set_text(buf);
    append_child(&run, t);
    append_child(p, run);
    buf.clear();
}

// ---------------------------------------------------------------------------
// 컨트롤
// ---------------------------------------------------------------------------

/// 컨트롤 코드(hh)의 뒤따르는 데이터를 소비한다. 본문에 보이는 텍스트는
/// `buf`에, 표는 `p`의 자식으로 승격한다.
///
/// 대부분의 컨트롤은 본체 마지막에 자기 코드를 한 번 더 기록하므로(dummy) 이를
/// 검증해 스트림 어긋남을 조기에 감지한다(LibreOffice hwpread.cxx와 동일).
fn read_control(
    cur: &mut Cursor,
    hh: u16,
    p: &NodeRef,
    buf: &mut String,
    ctx: &mut Hwp3Context,
    depth: usize,
) -> Result<()> {
    match hh {
        // 예약 영역(0-4, 12, 27)과 상호참조(29): 길이 명시 스킵 블록.
        // [길이 dword][코드 hchar][내용 n바이트].
        0..=4 | 12 | 27 | 29 => {
            let len = cur.read_u32()? as usize;
            check_dummy(cur, hh)?;
            cur.skip(len)?;
        }
        // 필드 코드(누름틀 등). 표시 텍스트는 일반 문자 스트림에 별도로 존재하므로
        // 세부 정보만 소비한다.
        5 => {
            let _size = cur.read_u32()?;
            check_dummy(cur, hh)?;
            cur.skip(2 + 4 + 2 + 22)?; // 종류, 예약, 위치 정보, 예약
            let len1 = cur.read_u32()? as usize;
            let len2 = cur.read_u32()? as usize;
            let len3 = cur.read_u32()? as usize;
            let binlen = cur.read_u32()? as usize;
            cur.skip(len1)?;
            cur.skip(len2)?;
            cur.skip(len3)?;
            cur.skip(binlen)?;
        }
        // 책갈피.
        6 => {
            let len = cur.read_u32()?;
            check_dummy(cur, hh)?;
            if len != 34 {
                return Err(invalid(format!("invalid bookmark length: {len}")));
            }
            cur.skip(34)?;
        }
        // 날짜 형식.
        7 => {
            cur.skip(80)?;
            check_dummy(cur, hh)?;
        }
        // 날짜 코드: 형식 40 hchar + [년, 월, 요일, 일, 시, 분].
        8 => {
            cur.skip(80)?;
            let year = cur.read_u16()?;
            let month = cur.read_u16()?;
            cur.read_u16()?; // 요일
            let day = cur.read_u16()?;
            cur.skip(4)?; // 시각
            check_dummy(cur, hh)?;
            if year > 0 {
                buf.push_str(&format!("{year}년 {month}월 {day}일"));
            }
        }
        // 탭.
        9 => {
            cur.skip(4)?; // 폭, 점 끌기
            check_dummy(cur, hh)?;
            buf.push('\t');
        }
        // 표/텍스트박스/수식/버튼.
        10 => {
            read_box_control(cur, p, buf, ctx, depth)?;
        }
        // 그림: [추가 정보 길이 dword][배치 정보 344바이트][추가 정보 n바이트]
        // → 캡션 문단 리스트. 캡션은 본문에 보이는 텍스트다.
        11 => {
            cur.skip(4)?; // 예약
            check_dummy(cur, hh)?;
            let follow = cur.read_u32()? as usize;
            cur.skip(344)?;
            cur.skip(follow)?;
            let caption = list_text(cur, ctx, depth + 1)?;
            buf.push_str(&caption);
        }
        // 선.
        14 => {
            cur.skip(4)?;
            check_dummy(cur, hh)?;
            cur.skip(84)?;
        }
        // 숨은설명: [예약 8바이트] → 문단 리스트. 숨긴 내용은 버린다.
        15 => {
            cur.skip(4)?;
            check_dummy(cur, hh)?;
            cur.skip(8)?;
            consume_para_list(cur, ctx, depth + 1)?;
        }
        // 머리말/꼬리말: [예약 8][구분 1][종류 1] → 문단 리스트. 버린다.
        16 => {
            cur.skip(4)?;
            check_dummy(cur, hh)?;
            cur.skip(8 + 2)?;
            consume_para_list(cur, ctx, depth + 1)?;
        }
        // 각주/미주: [예약 8][번호 2][종류 2][너비 2] → 문단 리스트. 버린다.
        17 => {
            cur.skip(4)?;
            check_dummy(cur, hh)?;
            cur.skip(8 + 6)?;
            consume_para_list(cur, ctx, depth + 1)?;
        }
        // 번호 넣기(18)/번호 바꾸기(19)/쪽번호달기(20)/홀수쪽시작·감추기(21).
        18..=21 => {
            cur.skip(4)?;
            check_dummy(cur, hh)?;
        }
        // 메일머지 표시.
        22 => {
            cur.skip(20)?;
            check_dummy(cur, hh)?;
        }
        // 글자겹침: 겹쳐진 글자들을 그대로 본문에 옮긴다.
        23 => {
            let mut compose = [0u16; 3];
            for c in &mut compose {
                *c = cur.read_u16()?;
            }
            check_dummy(cur, hh)?;
            for &c in compose.iter().filter(|&&c| c > 31) {
                append_hchar(c, buf);
            }
        }
        // 하이픈.
        24 => {
            cur.skip(2)?; // 너비
            check_dummy(cur, hh)?;
            buf.push('-');
        }
        // 제목/표/그림차례 표시.
        25 => {
            cur.skip(2)?;
            check_dummy(cur, hh)?;
        }
        // 찾아보기 표시: 키워드 2 × 60 hchar + 페이지 번호.
        26 => {
            cur.skip(240 + 2)?;
            check_dummy(cur, hh)?;
        }
        // 개요 모양/번호.
        28 => {
            cur.skip(60)?;
            check_dummy(cur, hh)?;
        }
        // 묶음 빈칸(30) / 고정폭 빈칸(31).
        30 | 31 => {
            check_dummy(cur, hh)?;
            buf.push(' ');
        }
        _ => unreachable!("caller guarantees hh <= 31 and hh != CH_END_PARA"),
    }
    Ok(())
}

/// 표/텍스트박스/수식/버튼(10): 식별 정보 8바이트 → 표 정보 84바이트 → 셀
/// 정보 27바이트×셀 개수 → 각 셀의 문단 리스트들 → 캡션 문단 리스트.
///
/// 박스 종류 0(표)·1(텍스트박스)은 hp:tbl로 승격하고, 수식(2)·버튼(3)은
/// 스트림만 소비한다.
fn read_box_control(
    cur: &mut Cursor,
    p: &NodeRef,
    buf: &mut String,
    ctx: &mut Hwp3Context,
    depth: usize,
) -> Result<()> {
    cur.skip(4)?; // 예약
    check_dummy(cur, 10)?;
    cur.skip(78)?; // 배치·크기·여백 등
    let kind = cur.read_u16()?;
    let ncell = cur.read_u16()? as usize;
    cur.read_u16()?; // 보호
    if ncell == 0 {
        return Err(invalid("box has no cells".into()));
    }

    // 셀 정보 27바이트: [줄 1][칸 1][색 2][위치 x 2][y 2][크기 w 2][h 2]
    // [나머지 14]. 위치·크기는 1/1800인치 단위(hunit).
    let mut cells = Vec::with_capacity(ncell);
    for _ in 0..ncell {
        let cell = cur.take(CELL_LEN)?;
        cells.push(CellGeom {
            x: u16::from_le_bytes([cell[4], cell[5]]),
            y: u16::from_le_bytes([cell[6], cell[7]]),
            w: u16::from_le_bytes([cell[8], cell[9]]),
            h: u16::from_le_bytes([cell[10], cell[11]]),
        });
    }

    let mut cell_paras = Vec::with_capacity(ncell);
    for _ in 0..ncell {
        let cell_root = el("tc-body");
        read_para_list(cur, &cell_root, ctx, depth + 1)?;
        cell_paras.push(cell_root);
    }
    let caption = list_text(cur, ctx, depth + 1)?;

    if kind <= 1 {
        if depth < MAX_TABLE_DEPTH {
            if let Some(tbl) = build_table(&cells, &cell_paras) {
                flush_run(p, buf);
                append_child(p, tbl);
            }
            if !caption.is_empty() {
                buf.push_str(&caption);
            }
        } else if !ctx.warnings.iter().any(|w| w.contains("nested table")) {
            ctx.warnings
                .push("nested table deeper than 8 levels skipped".to_string());
        }
    }
    Ok(())
}

/// 셀 한 개의 물리 좌표(1/1800인치).
struct CellGeom {
    x: u16,
    y: u16,
    w: u16,
    h: u16,
}

/// 셀 물리 좌표에서 행·열 경계를 유도해 hp:tbl로 조립한다. 경계는 모든 셀의
/// x·y 좌표를 정렬·중복 제거한 것이고, 병합(colSpan/rowSpan)은 셀 크기가
/// 덮는 경계 수다.
fn build_table(cells: &[CellGeom], cell_paras: &[NodeRef]) -> Option<NodeRef> {
    if cells.is_empty() {
        return None;
    }
    let mut xs: Vec<u16> = cells.iter().map(|c| c.x).collect();
    let mut ys: Vec<u16> = cells.iter().map(|c| c.y).collect();
    xs.sort_unstable();
    xs.dedup();
    ys.sort_unstable();
    ys.dedup();

    let col_of = |x: u16| xs.binary_search(&x).unwrap_or(0);
    let row_of = |y: u16| ys.binary_search(&y).unwrap_or(0);
    // start 좌표가 덮는 경계 수. size 0은 병합 없음으로 본다.
    let span = |start: u16, size: u16, bounds: &[u16]| -> u16 {
        let Ok(idx) = bounds.binary_search(&start) else {
            return 1;
        };
        if size == 0 {
            return 1;
        }
        let end = start.saturating_add(size);
        bounds[idx..]
            .iter()
            .take_while(|&&b| b < end)
            .count()
            .max(1) as u16
    };

    let mut placed: Vec<(usize, usize, u16, u16, &NodeRef)> = cells
        .iter()
        .zip(cell_paras)
        .map(|(c, paras)| {
            (
                row_of(c.y),
                col_of(c.x),
                span(c.x, c.w, &xs),
                span(c.y, c.h, &ys),
                paras,
            )
        })
        .collect();
    placed.sort_by_key(|&(r, c, _, _, _)| (r, c));

    let tbl = el("tbl");
    tbl.borrow_mut().set_attr("rowCnt", &ys.len().to_string());
    tbl.borrow_mut().set_attr("colCnt", &xs.len().to_string());
    for row in 0..ys.len() {
        let tr = el("tr");
        for (_, _, colspan, rowspan, paras) in placed.iter().filter(|&&(r, ..)| r == row) {
            let tc = el("tc");
            if *colspan > 1 || *rowspan > 1 {
                let span_el = el("cellSpan");
                span_el
                    .borrow_mut()
                    .set_attr("colSpan", &colspan.to_string());
                span_el
                    .borrow_mut()
                    .set_attr("rowSpan", &rowspan.to_string());
                append_child(&tc, span_el);
            }
            for child in &paras.borrow().children {
                append_child(&tc, child.clone());
            }
            append_child(&tr, tc);
        }
        append_child(&tbl, tr);
    }
    Some(tbl)
}

/// 문단 리스트를 읽어 텍스트만 추출한다(그림·표 캡션용).
fn list_text(cur: &mut Cursor, ctx: &mut Hwp3Context, depth: usize) -> Result<String> {
    let tmp = el("hs");
    read_para_list(cur, &tmp, ctx, depth)?;
    Ok(paragraphs_text(&tmp))
}

/// 문단 리스트를 읽어 버린다(머리말·꼬리말·각주·숨은설명 등 본문 밖 내용).
fn consume_para_list(cur: &mut Cursor, ctx: &mut Hwp3Context, depth: usize) -> Result<()> {
    let tmp = el("hs");
    read_para_list(cur, &tmp, ctx, depth)
}

/// 루트 아래 hp:p/run/t의 텍스트를 이어 붙인다.
fn paragraphs_text(root: &NodeRef) -> String {
    let mut out = String::new();
    fn walk(node: &NodeRef, out: &mut String) {
        let b = node.borrow();
        if b.is(HP, "t") {
            out.push_str(&b.text_or_empty());
        }
        for child in &b.children {
            walk(child, out);
        }
    }
    walk(root, &mut out);
    out
}

/// 컨트롤 본체 끝의 반복 코드가 자기 자신과 일치하는지 확인.
fn check_dummy(cur: &mut Cursor, hh: u16) -> Result<()> {
    let dummy = cur.read_u16()?;
    if dummy != hh {
        return Err(invalid(format!(
            "control marker mismatch (expected code {hh}, found {dummy})"
        )));
    }
    Ok(())
}

fn invalid(what: String) -> AppError {
    AppError(format!("invalid HWP 3.0 structure: {what}"))
}

// ---------------------------------------------------------------------------
// 저수준 커서와 트리 헬퍼
// ---------------------------------------------------------------------------

/// 바이트 슬라이스 위의 순차 커서. 모든 부족 읽기는 한 줄 오류가 된다.
struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn rest(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| invalid("stream overflow".into()))?;
        if end > self.data.len() {
            self.pos = self.data.len();
            return Err(invalid(format!(
                "unexpected end of stream (need {n} bytes)"
            )));
        }
        let out = &self.data[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn skip(&mut self, n: usize) -> Result<()> {
        self.take(n).map(|_| ())
    }

    fn read_u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn read_u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
}

/// HWPML 문단 네임스페이스의 요소를 만든다(hwp.rs와 동일).
fn el(local: &str) -> NodeRef {
    Rc::new(RefCell::new(Element::new("hp", local, HP)))
}

// ---------------------------------------------------------------------------
// 테스트
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::hwp3_to_markdown_bytes;

    /// 테스트용 최소 HWP 3.0 문서 빌더(레퍼런스 구조 그대로).
    struct Doc {
        body: Vec<u8>,
    }

    impl Doc {
        fn new() -> Self {
            let mut body = Vec::new();
            // 글꼴: 언어 7종 × (개수 1 + 이름 40바이트)
            for _ in 0..7 {
                body.extend_from_slice(&1u16.to_le_bytes());
                body.extend_from_slice(&[0u8; 40]);
            }
            // 스타일 1개
            body.extend_from_slice(&1u16.to_le_bytes());
            body.extend_from_slice(&[0u8; 238]);
            Doc { body }
        }

        /// 본문 밖 내장 문단 리스트(표 셀·캡션·각주 등)용 — 글꼴/스타일
        /// 헤더 없이 문단만 담는다.
        fn bare() -> Self {
            Doc { body: Vec::new() }
        }

        /// 문단 추가. `chars`는 CR(13)을 포함한 hchar 시퀀스, `extra`는
        /// 컨트롤 뒤따름 데이터(문자 스트림 밖 페이로드).
        fn para(&mut self, chars: &[u16], extra: &[u8]) -> &mut Self {
            let nch: usize = chars
                .iter()
                .map(|&c| {
                    if (c as usize) < 32 {
                        WSIZE[c as usize]
                    } else {
                        1
                    }
                })
                .sum();
            self.body.push(0); // 앞 문단 모양 재사용 없음
            self.body.extend_from_slice(&(nch as u16).to_le_bytes());
            self.body.extend_from_slice(&0u16.to_le_bytes()); // 줄 수
            self.body.extend_from_slice(&[0, 0]); // 글자모양 포함, 기타 플래그
            self.body.extend_from_slice(&0u32.to_le_bytes()); // 특수 문자 플래그
            self.body.push(0); // 스타일
            self.body.extend_from_slice(&[0u8; CSHAPE_LEN]); // 대표 글자모양
            self.body.extend_from_slice(&[0u8; PSHAPE_LEN]); // 문단모양
            let mut it = chars.iter();
            for &c in it.by_ref() {
                self.body.extend_from_slice(&c.to_le_bytes());
                if c < 32 && c != 13 {
                    break; // 컨트롤 뒤에는 페이로드가 이어진다
                }
            }
            self.body.extend_from_slice(extra);
            for &c in it {
                self.body.extend_from_slice(&c.to_le_bytes());
            }
            self
        }

        /// 문단 리스트 종결자(글자 수 0).
        fn end_list(&mut self) -> &mut Self {
            self.body.push(0);
            self.body.extend_from_slice(&0u16.to_le_bytes());
            self.body.extend_from_slice(&0u16.to_le_bytes());
            self.body.extend_from_slice(&[0, 0]);
            self.body.extend_from_slice(&0u32.to_le_bytes());
            self.body.push(0);
            self.body.extend_from_slice(&[0u8; CSHAPE_LEN]);
            self
        }

        fn build(&self, compressed: bool) -> Vec<u8> {
            let mut data = Vec::new();
            data.extend_from_slice(V30_SIGNATURE);
            let mut info = [0u8; 128];
            if compressed {
                info[124] = 1;
            }
            data.extend_from_slice(&info);
            data.extend_from_slice(&[0u8; 9 * 56 * 2]);
            if compressed {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                std::io::Write::write_all(&mut enc, &self.body).unwrap();
                data.extend_from_slice(&enc.finish().unwrap());
            } else {
                data.extend_from_slice(&self.body);
            }
            data
        }
    }

    /// 조합형 "가": 초성 ㄱ(2) 중성 ㅏ(3) 종성 없음(1).
    const GA: u16 = 0x8000 | (2 << 10) | (3 << 5) | 1;
    /// 조합형 "나": 초성 ㄴ(4) 중성 ㅏ(3).
    const NA: u16 = 0x8000 | (4 << 10) | (3 << 5) | 1;

    #[test]
    fn plain_text_paragraphs() {
        let mut doc = Doc::new();
        doc.para(&[b'H' as u16, b'i' as u16, GA, NA, 13], &[])
            .end_list();
        let (markdown, report) = hwp3_to_markdown_bytes(&doc.build(false), "t.hwp").unwrap();
        assert!(markdown.contains("Hi가나"), "{markdown}");
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn compressed_document() {
        let mut doc = Doc::new();
        doc.para(&[GA, NA, 13], &[]).end_list();
        let (markdown, report) = hwp3_to_markdown_bytes(&doc.build(true), "t.hwp").unwrap();
        assert!(markdown.contains("가나"), "{markdown}");
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn tab_and_space_controls_become_visible_text() {
        // 탭(9): 폭 2B + 점끌기 2B + 더미 2B. 묶음빈칸(30)은 더미만 따른다.
        // 빌더는 문단당 컨트롤 하나만 지원하므로 두 문단으로 나눈다.
        let mut tab_extra = Vec::new();
        tab_extra.extend_from_slice(&[0u8; 4]);
        tab_extra.extend_from_slice(&9u16.to_le_bytes());
        let mut doc = Doc::new();
        doc.para(&[b'a' as u16, 9, b'b' as u16, 13], &tab_extra);
        doc.para(&[b'c' as u16, 30, b'd' as u16, 13], &30u16.to_le_bytes());
        doc.end_list();
        let (markdown, _) = hwp3_to_markdown_bytes(&doc.build(false), "t.hwp").unwrap();
        assert!(markdown.contains("a\tb"), "{markdown}");
        assert!(markdown.contains("c d"), "{markdown}");
    }

    #[test]
    fn table_cells_promote_to_hp_tbl() {
        // 표(10): 2셀 1행. 셀 위치/크기로 행·열 경계를 계산한다.
        let mut extra = Vec::new();
        extra.extend_from_slice(&[0u8; 4]); // 예약
        extra.extend_from_slice(&10u16.to_le_bytes()); // 더미
        extra.extend_from_slice(&[0u8; 78]); // 표 정보 앞부분
        extra.extend_from_slice(&0u16.to_le_bytes()); // 박스 종류 = 표
        extra.extend_from_slice(&2u16.to_le_bytes()); // 셀 개수
        extra.extend_from_slice(&0u16.to_le_bytes()); // 보호
        let cell = |x: u16, y: u16, w: u16, h: u16| {
            let mut c = vec![0u8; 4]; // 줄, 칸, 색
            c.extend_from_slice(&x.to_le_bytes());
            c.extend_from_slice(&y.to_le_bytes());
            c.extend_from_slice(&w.to_le_bytes());
            c.extend_from_slice(&h.to_le_bytes());
            c.extend_from_slice(&[0u8; 15]);
            c
        };
        extra.extend_from_slice(&cell(0, 0, 100, 50));
        extra.extend_from_slice(&cell(100, 0, 100, 50));
        // 셀 문단 리스트 2개 + 캡션 리스트
        let mut inner = Doc::bare();
        inner.para(&[b'A' as u16, 13], &[]).end_list();
        inner.para(&[b'B' as u16, 13], &[]).end_list();
        inner.end_list();
        extra.extend_from_slice(&inner.body);

        let mut doc = Doc::new();
        doc.para(&[b'x' as u16, 10, 13], &extra).end_list();
        let (markdown, _) = hwp3_to_markdown_bytes(&doc.build(false), "t.hwp").unwrap();
        // 1행 표는 파이프 표로 배출(헤딩 후보), 셀 텍스트 A·B가 모두 보인다.
        assert!(markdown.contains("| A | B |"), "{markdown}");
        assert!(markdown.contains("x"), "{markdown}");
    }

    #[test]
    fn merged_cell_writes_colspan() {
        // 2×2 표에서 첫 셀이 두 열을 덮는 경우(w = 두 열 폭).
        let mut extra = Vec::new();
        extra.extend_from_slice(&[0u8; 4]);
        extra.extend_from_slice(&10u16.to_le_bytes());
        extra.extend_from_slice(&[0u8; 78]);
        extra.extend_from_slice(&0u16.to_le_bytes()); // 표
        extra.extend_from_slice(&3u16.to_le_bytes()); // 셀 3개
        extra.extend_from_slice(&0u16.to_le_bytes());
        let cell = |x: u16, y: u16, w: u16, h: u16| {
            let mut c = vec![0u8; 4];
            c.extend_from_slice(&x.to_le_bytes());
            c.extend_from_slice(&y.to_le_bytes());
            c.extend_from_slice(&w.to_le_bytes());
            c.extend_from_slice(&h.to_le_bytes());
            c.extend_from_slice(&[0u8; 15]);
            c
        };
        extra.extend_from_slice(&cell(0, 0, 200, 50)); // 첫 행 전체 병합
        extra.extend_from_slice(&cell(0, 50, 100, 50));
        extra.extend_from_slice(&cell(100, 50, 100, 50));
        let mut inner = Doc::bare();
        inner.para(&[b'1' as u16, 13], &[]).end_list();
        inner.para(&[b'2' as u16, 13], &[]).end_list();
        inner.para(&[b'3' as u16, 13], &[]).end_list();
        inner.end_list();
        extra.extend_from_slice(&inner.body);

        let mut doc = Doc::new();
        doc.para(&[10, 13], &extra).end_list();
        let (markdown, _) = hwp3_to_markdown_bytes(&doc.build(false), "t.hwp").unwrap();
        assert!(markdown.contains(r#"colspan="2""#), "{markdown}");
    }

    #[test]
    fn footnote_and_header_payloads_are_consumed_silently() {
        let mut doc = Doc::new();
        // 각주(17): 예약 8 + 번호 2 + 종류 2 + 너비 2 → 문단 리스트.
        let mut extra = Vec::new();
        extra.extend_from_slice(&[0u8; 4]);
        extra.extend_from_slice(&17u16.to_le_bytes());
        extra.extend_from_slice(&[0u8; 14]);
        let mut inner = Doc::bare();
        inner.para(&[NA, 13], &[]).end_list();
        extra.extend_from_slice(&inner.body);
        doc.para(&[b'a' as u16, 17, b'b' as u16, 13], &extra)
            .end_list();
        let (markdown, report) = hwp3_to_markdown_bytes(&doc.build(false), "t.hwp").unwrap();
        assert!(markdown.contains("ab"), "{markdown}");
        assert!(!markdown.contains("나"), "{markdown}");
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn signature_mismatch_is_an_error() {
        let bytes = b"not an hwp 3.0 file, definitely ..".to_vec();
        let Err(e) = Hwp3Parser.read(&bytes, "bad.hwp") else {
            panic!("garbage must not parse");
        };
        assert!(e.0.contains("signature mismatch"), "{}", e.0);
    }

    #[test]
    fn encrypted_document_is_rejected() {
        let mut data = Vec::new();
        data.extend_from_slice(V30_SIGNATURE);
        let mut info = [0u8; 128];
        info[96] = 1;
        data.extend_from_slice(&info);
        data.extend_from_slice(&[0u8; 200]);
        let Err(e) = Hwp3Parser.read(&data, "locked.hwp") else {
            panic!("encrypted document must not parse");
        };
        assert!(e.0.contains("encrypted"), "{}", e.0);
    }

    #[test]
    fn damaged_stream_with_partial_output_warns() {
        let mut doc = Doc::new();
        doc.para(&[GA, NA, 13], &[]).end_list();
        let mut bytes = doc.build(false);
        bytes.truncate(bytes.len() - 30); // 종결자 후반 잘라냄
        let model = Hwp3Parser.read(&bytes, "cut.hwp").unwrap();
        assert!(!model.sections.is_empty());
        assert!(
            model.warnings.iter().any(|w| w.contains("stopped early")),
            "{:?}",
            model.warnings
        );
    }
}
