//! 문서 바이트 → 마크다운 문자열 인메모리 변환 공개 API. HWPX 패키지는
//! `hwpx_to_markdown_bytes`(CLI `hwpx2md`), 이진 HWP 5.0은
//! `hwp5_to_markdown_bytes`(CLI `hwp5md`), HWP 3.0은 `hwp3_to_markdown_bytes`
//! (CLI `hwp3md`)가 진입점이다. 파일 I/O는 없으며, CLI와 Wasm(web/wasm)이
//! 함께 쓴다. 세 진입점은 형식을 엄격히 구분한다 — 어댑터 계층(adapter.rs)이
//! 매직 바이트로 감지해 잘못된 진입점은 한 줄 오류로 다른 쪽을 가리킨다.

pub use crate::shared::error;
pub mod adapter;
pub mod cli;
pub mod hwp;
pub mod hwp3;
pub mod hwp_images;
pub mod hwpx;
pub mod parse;
pub mod postprocess;
pub mod report;
pub use crate::shared::xmltree;

// dialect와 glyph는 common 크레이트의 단일 출처를 re-export한다.
// hwpx2md가 쓰지 않는 항목(glyph의 split_marker 등)까지 통째로 공유하므로
// dead_code 경고를 끈다.
#[allow(dead_code, unused_imports)]
mod dialect;
#[allow(unused_imports)]
use crate::shared::glyph;

pub use error::{AppError, Result};

/// 형식별 파서를 고르고, 매직 바이트가 진입점의 형식과 다르면 다른 쪽
/// 진입점을 가리키는 한 줄 오류로 거부한다.
fn with_format(
    format: adapter::DocumentFormat,
    bytes: &[u8],
    label: &str,
) -> Result<adapter::DocumentModel> {
    let Some(detected) = adapter::DocumentFormat::detect(bytes) else {
        return Err(AppError(format!(
            "{label}: not a HWPX package or HWP 3.0/5.0 binary document"
        )));
    };
    if detected != format {
        return Err(AppError(match detected {
            adapter::DocumentFormat::Hwp5 => {
                format!("{label}: HWP 5.0 binary detected — use hwp5md")
            }
            adapter::DocumentFormat::Hwp3 => {
                format!("{label}: HWP 3.0 document detected — use hwp3md")
            }
            adapter::DocumentFormat::Hwpx => {
                format!("{label}: HWPX package detected — use hwpx2md")
            }
        }));
    }
    adapter::parser_for(format)?.read(bytes, label)
}

/// 파서가 만든 문서 모델을 마크다운으로 바꾼다(형식 무관 공통 파이프라인).
fn model_to_markdown(
    model: adapter::DocumentModel,
    label: &str,
) -> Result<(String, report::Report)> {
    if model.sections.is_empty() {
        return Err(AppError(match model.format {
            adapter::DocumentFormat::Hwpx => format!("{label}: no HWPX section files found"),
            adapter::DocumentFormat::Hwp5 => format!("{label}: no HWP body sections found"),
            adapter::DocumentFormat::Hwp3 => format!("{label}: no HWP 3.0 body found"),
        }));
    }
    let (mut blocks, mut stats) = parse::sections_to_blocks(&model.sections, &model.superscripts);
    // 파서(어댑터) 경고가 파이프라인 경고보다 앞선다 — 입력 해석 순서다.
    stats.warnings = model.warnings.into_iter().chain(stats.warnings).collect();
    let raw = blocks.join("\n\n");
    let markdown = postprocess::postprocess_markdown(&raw);
    Ok((
        markdown,
        report::build(model.sections.len(), blocks.len(), stats),
    ))
}

/// HWPX 패키지 전용 진입점. `label`은 오류 메시지에 쓰이는 입력 출처(파일
/// 경로 등)다. 이진 HWP는 받지 않는다 — `hwp5_to_markdown_bytes` /
/// `hwp3_to_markdown_bytes`를 쓴다.
pub fn hwpx_to_markdown_bytes(bytes: &[u8], label: &str) -> Result<(String, report::Report)> {
    model_to_markdown(
        with_format(adapter::DocumentFormat::Hwpx, bytes, label)?,
        label,
    )
}

/// 이진 HWP 5.0(OLE 복합 문서) 전용 진입점. HWPX 패키지와 HWP 3.0은 받지
/// 않는다 — 각각 `hwpx_to_markdown_bytes`, `hwp3_to_markdown_bytes`를 쓴다.
pub fn hwp5_to_markdown_bytes(bytes: &[u8], label: &str) -> Result<(String, report::Report)> {
    model_to_markdown(
        with_format(adapter::DocumentFormat::Hwp5, bytes, label)?,
        label,
    )
}

/// HWP 3.0(한/글 3.0~97) 전용 진입점. HWPX 패키지와 이진 HWP 5.0은 받지
/// 않는다 — 각각 `hwpx_to_markdown_bytes`, `hwp5_to_markdown_bytes`를 쓴다.
pub fn hwp3_to_markdown_bytes(bytes: &[u8], label: &str) -> Result<(String, report::Report)> {
    model_to_markdown(
        with_format(adapter::DocumentFormat::Hwp3, bytes, label)?,
        label,
    )
}

#[cfg(test)]
mod tests {
    use super::hwpx::test_fixtures::{fixture_hwpx, fixture_hwpx_with_header};
    use super::*;

    #[test]
    fn converts_plain_paragraph_document() {
        let section = r#"<?xml version="1.0" encoding="utf-8"?><hp:hs xmlns:hp="http://www.hancom.co.kr/hwpml/2011/paragraph"><hp:p><hp:run><hp:t>제목</hp:t></hp:run></hp:p><hp:p><hp:run><hp:t>본문 텍스트</hp:t></hp:run></hp:p></hp:hs>"#;
        let bytes = fixture_hwpx(&[("Contents/section0.xml", section)]);
        let (markdown, report) = hwpx_to_markdown_bytes(&bytes, "test.hwpx").unwrap();
        assert!(markdown.contains("제목"));
        assert!(markdown.contains("본문 텍스트"));
        assert_eq!(report.sections, 1);
        assert_eq!(report.paragraph_count, 2);
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn hwpx_entry_rejects_hwp_binary_and_points_to_hwp5md() {
        let mut bytes = vec![0xD0u8, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
        bytes.extend(std::iter::repeat(0u8).take(512));
        let Err(e) = hwpx_to_markdown_bytes(&bytes, "doc.hwp") else {
            panic!("HWP bytes must not parse through the hwpx entry");
        };
        assert!(
            e.0.contains("HWP 5.0 binary detected — use hwp5md"),
            "{}",
            e.0
        );
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn hwp5_entry_rejects_hwpx_package_and_points_to_hwpx2md() {
        let bytes = fixture_hwpx(&[]);
        let Err(e) = hwp5_to_markdown_bytes(&bytes, "doc.hwpx") else {
            panic!("HWPX bytes must not parse through the hwp5 entry");
        };
        assert!(
            e.0.contains("HWPX package detected — use hwpx2md"),
            "{}",
            e.0
        );
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn hwp5_entry_rejects_unknown_formats_with_one_line_error() {
        let Err(e) = hwp5_to_markdown_bytes(b"plain text", "doc.txt") else {
            panic!("unknown format must be an error");
        };
        assert_eq!(
            e.0,
            "doc.txt: not a HWPX package or HWP 3.0/5.0 binary document"
        );
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn hwp3_entry_rejects_hwp5_binary_and_points_to_hwp5md() {
        let mut bytes = vec![0xD0u8, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
        bytes.extend(std::iter::repeat(0u8).take(512));
        let Err(e) = hwp3_to_markdown_bytes(&bytes, "doc.hwp") else {
            panic!("HWP 5.0 bytes must not parse through the hwp3 entry");
        };
        assert!(
            e.0.contains("HWP 5.0 binary detected — use hwp5md"),
            "{}",
            e.0
        );
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn hwp5_entry_rejects_hwp3_document_and_points_to_hwp3md() {
        let bytes = crate::parse::hwp3::V30_SIGNATURE.to_vec();
        let Err(e) = hwp5_to_markdown_bytes(&bytes, "doc.hwp") else {
            panic!("HWP 3.0 bytes must not parse through the hwp5 entry");
        };
        assert!(
            e.0.contains("HWP 3.0 document detected — use hwp3md"),
            "{}",
            e.0
        );
    }

    #[test]
    fn missing_sections_is_a_hard_error() {
        let bytes = fixture_hwpx(&[]);
        let e = hwpx_to_markdown_bytes(&bytes, "empty.hwpx").unwrap_err();
        assert!(e.0.contains("no HWPX section files found"), "{}", e.0);
    }

    #[test]
    fn memo_fields_do_not_leak_into_output() {
        let section = r#"<?xml version="1.0" encoding="utf-8"?><hp:hs xmlns:hp="http://www.hancom.co.kr/hwpml/2011/paragraph"><hp:p><hp:run><hp:fieldBegin type="MEMO" id="m1"/><hp:t>숨긴 메모</hp:t><hp:fieldEnd beginIDRef="m1"/></hp:run><hp:run><hp:t>보이는 텍스트</hp:t></hp:run></hp:p></hp:hs>"#;
        let bytes = fixture_hwpx(&[("Contents/section0.xml", section)]);
        let (markdown, report) = hwpx_to_markdown_bytes(&bytes, "test.hwpx").unwrap();
        assert!(markdown.contains("보이는 텍스트"));
        assert!(!markdown.contains("숨긴 메모"));
        assert_eq!(report.paragraph_count, 1);
    }

    #[test]
    fn superscript_closing_caret_restored_only_when_text_follows() {
        // 닫는 윗첨자 표식은 공백 없이 다른 글자가 바로 붙을 때만 복원한다.
        // 공백·문단 끝 뒤에는 `^` 하나면 왕복 손실이 없고, 붉은 별표 변형은
        // 윗첨자 표식 대상이 아니다.
        let header = r##"<?xml version="1.0" encoding="utf-8"?><hh:header xmlns:hh="http://www.hancom.co.kr/hwpml/2011/head"><hh:charProperties itemCnt="2"><hh:charPr id="7"><hh:supscript/></hh:charPr><hh:charPr id="8" textColor="#FF0000"><hh:supscript/></hh:charPr></hh:charProperties></hh:header>"##;
        let section = r#"<?xml version="1.0" encoding="utf-8"?><hp:hs xmlns:hp="http://www.hancom.co.kr/hwpml/2011/paragraph"><hp:p><hp:run><hp:t>앞</hp:t></hp:run><hp:run charPrIDRef="7"><hp:t>둘</hp:t></hp:run><hp:run><hp:t>만</hp:t></hp:run></hp:p><hp:p><hp:run><hp:t>앞</hp:t></hp:run><hp:run charPrIDRef="7"><hp:t>둘</hp:t></hp:run><hp:run><hp:t> 뒤</hp:t></hp:run></hp:p><hp:p><hp:run charPrIDRef="7"><hp:t>끝</hp:t></hp:run></hp:p><hp:p><hp:run><hp:t>빨강</hp:t></hp:run><hp:run charPrIDRef="8"><hp:t>*</hp:t></hp:run><hp:run><hp:t>다음</hp:t></hp:run></hp:p><hp:p><hp:run><hp:t>결과는 </hp:t></hp:run><hp:run charPrIDRef="7"><hp:t>②</hp:t></hp:run><hp:run><hp:t>. 그래서</hp:t></hp:run></hp:p></hp:hs>"#;
        let bytes = fixture_hwpx_with_header(&[("Contents/section0.xml", section)], header);
        let (markdown, _) = hwpx_to_markdown_bytes(&bytes, "test.hwpx").unwrap();
        assert!(markdown.contains("앞^둘^만"), "{}", markdown);
        assert!(markdown.contains("앞^둘 뒤"), "{}", markdown);
        assert!(markdown.contains("^끝"), "{}", markdown);
        assert!(!markdown.contains("^끝^"), "{}", markdown);
        assert!(markdown.contains("빨강*다음"), "{}", markdown);
        assert!(!markdown.contains("빨강^*다음"), "{}", markdown);
        // 마침표는 종결 문자라 닫는 표식 없이도 왕복이 무손실이다.
        assert!(markdown.contains("결과는 ^②. 그래서"), "{}", markdown);
        assert!(!markdown.contains("^②^. 그래서"), "{}", markdown);
    }

    #[test]
    fn page_number_control_is_not_imported() {
        // 본문에 페이지 번호 컨트롤(hp:pageNum)만 남은 문서는 빈 출력이다.
        let section = r#"<?xml version="1.0" encoding="utf-8"?><hp:hs xmlns:hp="http://www.hancom.co.kr/hwpml/2011/paragraph"><hp:p><hp:run charPrIDRef="10"><hp:ctrl><hp:pageNum pos="BOTTOM_CENTER" formatType="DIGIT" sideChar="-"/></hp:ctrl><hp:t/></hp:run></hp:p></hp:hs>"#;
        let bytes = fixture_hwpx(&[("Contents/section0.xml", section)]);
        let (markdown, report) = hwpx_to_markdown_bytes(&bytes, "page-no.hwpx").unwrap();
        assert!(markdown.trim().is_empty(), "{}", markdown);
        assert_eq!(report.paragraph_count, 0);
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn body_text_around_page_number_control_survives() {
        // 페이지 번호 컨트롤은 무시하되 같은 문단의 실제 본문은 살린다.
        let section = r#"<?xml version="1.0" encoding="utf-8"?><hp:hs xmlns:hp="http://www.hancom.co.kr/hwpml/2011/paragraph"><hp:p><hp:run><hp:ctrl><hp:pageNum pos="BOTTOM_CENTER" formatType="DIGIT" sideChar="-"/></hp:ctrl><hp:t/></hp:run><hp:run><hp:t>본문 텍스트</hp:t></hp:run></hp:p></hp:hs>"#;
        let bytes = fixture_hwpx(&[("Contents/section0.xml", section)]);
        let (markdown, report) = hwpx_to_markdown_bytes(&bytes, "test.hwpx").unwrap();
        assert!(markdown.contains("본문 텍스트"));
        assert_eq!(report.paragraph_count, 1);
    }
}
