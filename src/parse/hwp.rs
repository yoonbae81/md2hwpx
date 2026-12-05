//! 이진 HWP(OLE 복합 문서, 한/글 5.0) 파서 어댑터.
//!
//! `hwp` 크레이트로 OLE 스트림과 문단 레코드를 읽고, parse 파이프라인이
//! 아는 HWPML(hp: 트리)로 승격한다. HWPX 파일로 변환하는 것이 아니다 —
//! 트리는 메모리에서만 살고, 구조 복원(헤딩·불릿·표 등)은 공용 파이프라인과
//! 후처리가 텍스트 패턴으로 수행한다.
//!
//! 승격 규칙:
//! - 문단은 hp:p, 텍스트 run은 hp:run > hp:t. UTF-16 코드 단위를 모아
//!   서러게이트 쌍을 포함해 디코딩한다. 묶음/고정폭 빈칸은 공백 1개,
//!   줄나눔(Shift+Enter)은 hp:lineBreak로 옮긴다.
//! - 표 컨트롤은 그 자리의 hp:tbl로 승격한다(셀 문단은 재귀 승격).
//! - 글머리표 문단은 글머리표 문자를, 번호/개요 문단은 문단 번호 형식
//!   (number_format의 `$N` 자리에 수준별 카운터)을 렌더링해 본문 앞에 붙인다.
//!   나머지 컨트롤(머리말·각주·필드·그리기 개체 등)은 본문이 아니므로 버린다.
//! - 탭과 자동 번호 이외의 인라인 컨트롤은 레이아웃 정보라 HWPX 경로가
//!   hp:tab을 다루지 않는 것과 마찬가지로 버린다.

use std::cell::RefCell;
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;

use hwp::hwp::doc_info::bullet::Bullet;
use hwp::hwp::doc_info::numbering::Numbering;
use hwp::hwp::doc_info::paragraph_shape::{ParagraphHeadingKind, ParagraphShape};
use hwp::hwp::paragraph::char::{Char, CharControls};
use hwp::hwp::paragraph::control::table::{Cell, TableControl};
use hwp::hwp::paragraph::control::Control;
use hwp::hwp::paragraph::Paragraph;
use hwp::hwp::HWP;

use crate::shared::error::{AppError, Result};
use crate::shared::xmltree::{append_child, Element, HP, NodeRef};

use super::adapter::{DocumentFormat, DocumentModel, DocumentParser};

/// 셀 문단 안 표의 재귀 승격 상한. 이보다 깊은 중첩 표는 경고와 함께 버린다.
const MAX_TABLE_DEPTH: usize = 8;

pub struct HwpParser;

impl DocumentParser for HwpParser {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Hwp5
    }

    fn read(&self, bytes: &[u8], label: &str) -> Result<DocumentModel> {
        // hwp 크레이트는 잘못된 입력에서 panic한다(unwrap/assert). 파서가
        // 거부한 파일을 프로세스가 죽는 대신 한 줄 오류로 바꾸되, 기본 훅의
        // panic dump는 소리 없이 지운다.
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let parsed = catch_unwind(AssertUnwindSafe(|| HWP::from_bytes(bytes)));
        std::panic::set_hook(previous_hook);
        let doc = parsed.map_err(|_| {
            AppError(format!(
                "{label}: cannot parse HWP binary document (encrypted, distributed, or unsupported version)"
            ))
        })?;
        if doc.header.flags.encrypted {
            return Err(AppError(format!(
                "{label}: encrypted HWP documents are not supported"
            )));
        }
        // 배포용 문서는 ViewText에 실제 본문을 담는다(from_bytes가 읽어 둔다).
        let body = doc.view_texts.as_ref().unwrap_or(&doc.body_texts);
        let mut ctx = HwpContext::from_doc(&doc);
        let mut counters = NumberingCounters::default();
        let mut sections = Vec::new();
        for section in &body.sections {
            let root = el("hs");
            for paragraph in &section.paragraphs {
                if let Some(p) = paragraph_to_hp(paragraph, &mut ctx, &mut counters, 0) {
                    append_child(&root, p);
                }
            }
            sections.push(root);
        }
        Ok(DocumentModel {
            format: DocumentFormat::Hwp5,
            sections,
            superscripts: Default::default(),
            warnings: std::mem::take(&mut ctx.warnings),
        })
    }
}

// ---------------------------------------------------------------------------
// 승격에 필요한 문서 정보의 얇은 스냅샷
// ---------------------------------------------------------------------------

/// 문단 모양 중 승격에 필요한 것만. 테스트에서 임의 구성이 가능하도록
/// hwp 크레이트 타입(Clone 없는 enum 포함)에서 분리한다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeadKind {
    None,
    Bullet,
    Numbering,
}

#[derive(Debug, Clone)]
struct ShapeInfo {
    kind: HeadKind,
    /// 문단 번호 ID 또는 글머리표 ID 참조값.
    numbering_bullet_id: u16,
    heading_level: u8,
}

#[derive(Debug, Clone)]
struct BulletInfo {
    ch: char,
    use_image: bool,
}

#[derive(Debug, Clone)]
struct NumberingHead {
    start_number: Option<u32>,
    format: String,
}

#[derive(Debug, Clone)]
struct NumberingInfo {
    start: u32,
    heads: Vec<NumberingHead>,
}

/// 문서 단위 정보와 경고. 승격 함수는 이 스냅샷만 본다.
struct HwpContext {
    shapes: Vec<ShapeInfo>,
    bullets: Vec<BulletInfo>,
    numberings: Vec<NumberingInfo>,
    nested_table_warned: bool,
    warnings: Vec<String>,
}

impl HwpContext {
    fn from_doc(doc: &HWP) -> Self {
        let mappings = &doc.doc_info.id_mappings;
        HwpContext {
            shapes: mappings
                .paragraph_shapes
                .iter()
                .map(|s| ShapeInfo {
                    kind: match s.heading_kind {
                        ParagraphHeadingKind::None => HeadKind::None,
                        ParagraphHeadingKind::Bullet => HeadKind::Bullet,
                        ParagraphHeadingKind::Number | ParagraphHeadingKind::Outline => {
                            HeadKind::Numbering
                        }
                    },
                    numbering_bullet_id: s.numbering_bullet_id,
                    heading_level: s.heading_level,
                })
                .collect(),
            bullets: mappings.bullets.iter().map(bullet_info).collect(),
            numberings: mappings.numberings.iter().map(numbering_info).collect(),
            nested_table_warned: false,
            warnings: Vec::new(),
        }
    }
}

fn bullet_info(bullet: &Bullet) -> BulletInfo {
    BulletInfo {
        ch: bullet.bullet_char,
        use_image: bullet.use_image,
    }
}

fn numbering_info(numbering: &Numbering) -> NumberingInfo {
    NumberingInfo {
        start: numbering.start as u32,
        heads: numbering
            .paragraph_heads
            .iter()
            .map(|h| NumberingHead {
                start_number: h.start_number,
                format: h.number_format.clone(),
            })
            .collect(),
    }
}

/// 문단 번호 ID별 수준 카운터. 0은 "아직 사용 전"이고 첫 사용 시 시작 번호를
/// 채운다. 문단 번호는 문서 단위로 이어진다(섹션 경계에서 리셋하지 않는다).
#[derive(Default)]
struct NumberingCounters {
    counters: HashMap<u16, Vec<u32>>,
}

// ---------------------------------------------------------------------------
// 문단 승격
// ---------------------------------------------------------------------------

fn paragraph_to_hp(
    paragraph: &Paragraph,
    ctx: &mut HwpContext,
    counters: &mut NumberingCounters,
    depth: usize,
) -> Option<NodeRef> {
    let p = el("p");
    let prefix = heading_prefix(
        paragraph.header.paragraph_shape_id,
        ctx,
        counters,
    );
    let mut buf: Vec<u16> = Vec::new();
    buf.extend(prefix.unwrap_or_default().encode_utf16());
    let mut control_index = 0usize;
    for ch in &paragraph.char_list.chars {
        match ch {
            Char::CharCode(code) => buf.push(*code),
            Char::CharControl(CharControls::LineBreak) => {
                flush_run(&p, &mut buf, true);
            }
            Char::CharControl(CharControls::ParaBreak) => break,
            Char::CharControl(CharControls::Hyphen) => buf.push('-' as u16),
            Char::CharControl(CharControls::KeepWordSpace)
            | Char::CharControl(CharControls::FixedWidthSpace) => buf.push(' ' as u16),
            Char::CharControl(_) => {}
            Char::ExtendedControl(..) => {
                let control = paragraph.controls.get(control_index).cloned();
                control_index += 1;
                match control {
                    Some(Control::Table(table)) if depth < MAX_TABLE_DEPTH => {
                        flush_run(&p, &mut buf, false);
                        if let Some(tbl) = table_to_hp(&table, ctx, counters, depth + 1) {
                            append_child(&p, tbl);
                        }
                    }
                    Some(Control::Table(_)) => {
                        if !ctx.nested_table_warned {
                            ctx.nested_table_warned = true;
                            ctx.warnings.push(
                                "nested table deeper than 8 levels skipped".to_string(),
                            );
                        }
                    }
                    // 자동 번호는 본문에 보이는 텍스트(번호 모양 렌더링)다.
                    Some(Control::AutoNumber(auto_number)) => {
                        buf.extend(auto_number.to_string().encode_utf16());
                    }
                    _ => {}
                }
            }
            Char::InlineControl(..) => {}
        }
    }
    flush_run(&p, &mut buf, false);
    if p.borrow().children.is_empty() {
        return None;
    }
    Some(p)
}

/// 누적된 UTF-16 버퍼를 하나의 run으로 내보낸다. `line_break`이면 run 안에
/// hp:lineBreak를 붙인다(parse::t_parts/paragraph_parts가 같은 위치를 읽는다).
fn flush_run(p: &NodeRef, buf: &mut Vec<u16>, line_break: bool) {
    if buf.is_empty() && !line_break {
        return;
    }
    let run = el("run");
    if !buf.is_empty() {
        let t = el("t");
        t.borrow_mut().set_text(&String::from_utf16_lossy(buf));
        append_child(&run, t);
        buf.clear();
    }
    if line_break {
        append_child(&run, el("lineBreak"));
    }
    append_child(p, run);
}

/// 문단 모양의 문단 머리(글머리표/번호/개요)를 본문 앞에 붙을 텍스트로
/// 렌더링한다. 머리 없는 문단은 None.
fn heading_prefix(
    shape_id: u16,
    ctx: &mut HwpContext,
    counters: &mut NumberingCounters,
) -> Option<String> {
    let shape = ctx.shapes.get(shape_id as usize)?;
    match shape.kind {
        HeadKind::None => None,
        HeadKind::Bullet => {
            let bullet = ctx.bullets.get(shape.numbering_bullet_id as usize)?;
            // 이미지 글머리표는 문자로 옮길 값이 없고, 공백 문자는 머리가
            // 아니다(레이아웃 흔적).
            if bullet.use_image || bullet.ch.is_whitespace() {
                return None;
            }
            Some(format!("{} ", bullet.ch))
        }
        HeadKind::Numbering => {
            let numbering = ctx.numberings.get(shape.numbering_bullet_id as usize)?;
            let level = shape.heading_level as usize + 1;
            let levels = counters
                .counters
                .entry(shape.numbering_bullet_id)
                .or_insert_with(|| vec![0; numbering.heads.len().max(level)]);
            if levels.len() < level {
                levels.resize(level, 0);
            }
            let idx = level - 1;
            if levels[idx] == 0 {
                levels[idx] = numbering
                    .heads
                    .get(idx)
                    .and_then(|h| h.start_number)
                    .unwrap_or(if idx == 0 { numbering.start } else { 1 });
            } else {
                levels[idx] += 1;
            }
            for deeper in levels[idx + 1..].iter_mut() {
                *deeper = 0;
            }
            let format = numbering
                .heads
                .get(idx)
                .map(|h| h.format.as_str())
                .unwrap_or("");
            let mut out = render_number_format(format, levels);
            if out.is_empty() {
                // 형식 문자열이 비어 있으면 "N. "이 표준 형태다.
                out = format!("{}. ", levels[idx]);
            }
            if !out.ends_with(' ') {
                out.push(' ');
            }
            Some(out)
        }
    }
}

/// 문단 번호 형식 문자열의 `$N`을 N수준 카운터로 바꾼다. 테스트를 위해
/// 문서 정보와 분리된 순수 함수로 둔다.
fn render_number_format(format: &str, levels: &[u32]) -> String {
    let mut out = String::new();
    let mut chars = format.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '$' {
            if let Some(d @ '1'..='9') = chars.peek().copied() {
                chars.next();
                let idx = (d as u8 - b'0') as usize;
                out.push_str(&levels.get(idx - 1).copied().unwrap_or(0).to_string());
                continue;
            }
        }
        out.push(c);
    }
    out
}

// ---------------------------------------------------------------------------
// 표 승격
// ---------------------------------------------------------------------------

fn table_to_hp(
    table: &TableControl,
    ctx: &mut HwpContext,
    counters: &mut NumberingCounters,
    depth: usize,
) -> Option<NodeRef> {
    if table.cells.is_empty() {
        ctx.warnings
            .push("damaged table skipped: no cells".to_string());
        return None;
    }
    let tbl = el("tbl");
    tbl.borrow_mut()
        .set_attr("rowCnt", &table.record.rows.to_string());
    tbl.borrow_mut()
        .set_attr("colCnt", &table.record.cols.to_string());
    // 셀은 행 주소(r)·열 주소(c)를 스스로 담고 있어 도착 순서와 무관하게
    // 배치한다. 한 행의 셀들은 열 주소 순으로 정렬한다.
    let mut cells: Vec<&Cell> = table.cells.iter().collect();
    cells.sort_by_key(|c| (c.row, c.column));
    let mut by_row: HashMap<u16, Vec<&Cell>> = HashMap::new();
    for cell in cells {
        by_row.entry(cell.row).or_default().push(cell);
    }
    for row in 0..table.record.rows {
        let tr = el("tr");
        let empty: Vec<&Cell> = Vec::new();
        let row_cells = by_row.get(&row).unwrap_or(&empty);
        for cell in row_cells {
            let tc = el("tc");
            if cell.col_span > 1 || cell.row_span > 1 {
                let span = el("cellSpan");
                span.borrow_mut()
                    .set_attr("colSpan", &cell.col_span.to_string());
                span.borrow_mut()
                    .set_attr("rowSpan", &cell.row_span.to_string());
                append_child(&tc, span);
            }
            for paragraph in &cell.paragraph_list.paragraphs {
                if let Some(p) = paragraph_to_hp(paragraph, ctx, counters, depth) {
                    append_child(&tc, p);
                }
            }
            append_child(&tr, tc);
        }
        append_child(&tbl, tr);
    }
    Some(tbl)
}

// ---------------------------------------------------------------------------
// 트리 헬퍼
// ---------------------------------------------------------------------------

/// HWPML 문단 네임스페이스의 요소를 만든다.
fn el(local: &str) -> NodeRef {
    Rc::new(RefCell::new(Element::new("hp", local, HP)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn garbage_ole_bytes_become_a_one_line_error() {
        // OLE 매직 뒤 엉터리 바이트 — 파서 panic이 프로세스 중단이 아니라
        // 한 줄 오류로 나와야 한다.
        let mut bytes = OLE_TEST_PREFIX.to_vec();
        bytes.extend(std::iter::repeat(0u8).take(512));
        let Err(e) = HwpParser.read(&bytes, "bad.hwp") else {
            panic!("garbage must not parse");
        };
        assert!(e.0.contains("cannot parse HWP binary document"), "{}", e.0);
    }

    /// OLE 복합 문서 매직 바이트.
    const OLE_TEST_PREFIX: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

    fn shape(kind: HeadKind, numbering_bullet_id: u16, heading_level: u8) -> ShapeInfo {
        ShapeInfo {
            kind,
            numbering_bullet_id,
            heading_level,
        }
    }

    #[test]
    fn number_prefix_counts_levels_and_resets_deeper_ones() {
        let ctx_shapes = vec![shape(HeadKind::Numbering, 0, 0)];
        let numbering = NumberingInfo {
            start: 1,
            heads: vec![
                NumberingHead {
                    start_number: None,
                    format: "$1. ".to_string(),
                },
                NumberingHead {
                    start_number: None,
                    format: "$1.$2 ".to_string(),
                },
            ],
        };
        let mut ctx = HwpContext {
            shapes: ctx_shapes,
            bullets: vec![],
            numberings: vec![numbering],
            nested_table_warned: false,
            warnings: Vec::new(),
        };
        let mut counters = NumberingCounters::default();
        // 1수준 2회.
        assert_eq!(heading_prefix(0, &mut ctx, &mut counters).unwrap(), "1. ");
        assert_eq!(heading_prefix(0, &mut ctx, &mut counters).unwrap(), "2. ");
        // 2수준 문단 모양(레벨 1)을 추가해 1.1 → 1.2 → 다음 1수준은 3. 이어야 한다.
        ctx.shapes
            .push(shape(HeadKind::Numbering, 0, 1));
        assert_eq!(heading_prefix(1, &mut ctx, &mut counters).unwrap(), "2.1 ");
        assert_eq!(heading_prefix(1, &mut ctx, &mut counters).unwrap(), "2.2 ");
        assert_eq!(heading_prefix(0, &mut ctx, &mut counters).unwrap(), "3. ");
    }

    #[test]
    fn number_prefix_uses_start_number_and_empty_format_falls_back_to_n_dot() {
        let mut ctx = HwpContext {
            shapes: vec![shape(HeadKind::Numbering, 0, 0)],
            bullets: vec![],
            numberings: vec![NumberingInfo {
                start: 5,
                heads: vec![NumberingHead {
                    start_number: None,
                    format: String::new(),
                }],
            }],
            nested_table_warned: false,
            warnings: Vec::new(),
        };
        let mut counters = NumberingCounters::default();
        // 형식 문자열이 비으면 "N. "으로 렌더링하고, 시작 번호(numbering.start)를 쓴다.
        assert_eq!(heading_prefix(0, &mut ctx, &mut counters).unwrap(), "5. ");
    }

    #[test]
    fn bullet_prefix_keeps_glyph_and_space() {
        let mut ctx = HwpContext {
            shapes: vec![shape(HeadKind::Bullet, 0, 0)],
            bullets: vec![BulletInfo {
                ch: '○',
                use_image: false,
            }],
            numberings: vec![],
            nested_table_warned: false,
            warnings: Vec::new(),
        };
        let mut counters = NumberingCounters::default();
        assert_eq!(heading_prefix(0, &mut ctx, &mut counters).unwrap(), "○ ");
    }

    #[test]
    fn image_and_whitespace_bullets_are_not_prefixes() {
        let mut ctx = HwpContext {
            shapes: vec![shape(HeadKind::Bullet, 0, 0)],
            bullets: vec![BulletInfo {
                ch: ' ',
                use_image: true,
            }],
            numberings: vec![],
            nested_table_warned: false,
            warnings: Vec::new(),
        };
        let mut counters = NumberingCounters::default();
        assert_eq!(heading_prefix(0, &mut ctx, &mut counters), None);
    }

    #[test]
    fn render_number_format_substitutes_dollar_placeholders() {
        let levels = [2, 1, 3];
        assert_eq!(render_number_format("$1.$2 ", &levels), "2.1 ");
        assert_eq!(render_number_format("가)$1 ", &levels), "가)2 ");
        // 없는 수준은 0(해당 수준 미사용), 자리표시자가 아닌 $는 그대로 둔다.
        assert_eq!(render_number_format("$9-", &levels), "0-");
        assert_eq!(render_number_format("$ ", &levels), "$ ");
    }

    #[test]
    fn renders_plain_text_paragraph_as_hp_tree() {
        // hwp 크레이트 문단을 수작업 구성한다: 텍스트 1문단 + Shift+Enter.
        let header = hwp::hwp::paragraph::header::ParagraphHeader {
            ctrl_mask: hwp::hwp::paragraph::header::CtrlMask {
                section_column_definition: false,
                field_start: false,
                field_end: false,
                tab: false,
                line_break: true,
                shape_object_table: false,
                paragraph_break: false,
                hidden_comment: false,
                header_footer: false,
                headnote_footnote: false,
                auto_number: false,
                page_break: false,
                book_mark_index_mark: false,
                sub_text: false,
                hyphen: false,
                keep_word_space: false,
                fixed_width_space: false,
            },
            paragraph_shape_id: 0,
            style_id: 0,
            section_break: false,
            columns_break: false,
            page_break: false,
            column_break: false,
            chars: 5,
            char_shapes: 0,
            ranges: 0,
            aligns: 0,
            instance_id: 0,
            tracking_change_merged: None,
        };
        let paragraph = Paragraph {
            header,
            char_list: hwp::hwp::paragraph::char_list::CharList {
                chars: vec![
                    Char::CharCode('가' as u16),
                    Char::CharCode('나' as u16),
                    Char::CharControl(CharControls::LineBreak),
                    Char::CharCode('다' as u16),
                    Char::CharControl(CharControls::ParaBreak),
                ],
            },
            char_shapes: Vec::new(),
            line_segments: Vec::new(),
            range_tags: Vec::new(),
            controls: Vec::new(),
            unknown: Vec::new(),
        };
        let mut ctx = HwpContext {
            shapes: vec![shape(HeadKind::None, 0, 0)],
            bullets: vec![],
            numberings: vec![],
            nested_table_warned: false,
            warnings: Vec::new(),
        };
        let mut counters = NumberingCounters::default();
        let p = paragraph_to_hp(&paragraph, &mut ctx, &mut counters, 0).unwrap();
        let text: String = crate::shared::xmltree::text_nodes(&p)
            .iter()
            .map(|n| n.borrow().text_or_empty())
            .collect();
        assert_eq!(text, "가나다");
        let has_line_break = crate::shared::xmltree::find_desc(&p, HP, "lineBreak").is_some();
        assert!(has_line_break);
    }
}
