//! 문서 파서 어댑터 계층 — 입력 바이트의 형식(HWPX 패키지 / 이진 HWP)에
//! 따라 같은 계약(`DocumentModel`)을 내놓는 파서를 골라 돌린다.
//!
//! parse.rs 이하 파이프라인은 HWPML(hp: 트리)만 알며, 문서 구조 복원(헤딩·
//! 불릿·표)은 텍스트 패턴으로 수행한다. 따라서 어댑터의 계약은 "바이트 →
//! 섹션 HWPML 트리 + 윗첨자 charPr"이고, HWP 어댑터(`hwp.rs`)는 이진 HWP를
//! 같은 hp: 트리로 승격한다. 파일을 HWPX로 변환하는 것이 아니라 파싱 입력을
//! 정규화하는 것이다.

use crate::shared::error::{AppError, Result};
use crate::shared::xmltree::NodeRef;

use super::hwpx::SuperscriptCharPrs;

/// OLE 복합 문서(이진 HWP) 매직 바이트.
const OLE_SIGNATURE: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

/// 지원하는 문서 형식. 매직 바이트로 감지한다 — 확장자는 근거가 아니다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentFormat {
    /// HWPX 패키지(zip, `Contents/section*.xml`).
    Hwpx,
    /// 이진 HWP(OLE 복합 문서, 한/글 5.0).
    Hwp5,
    /// HWP 3.0(단일 스트림, 한/글 3.0~97).
    Hwp3,
}

impl DocumentFormat {
    pub fn name(self) -> &'static str {
        match self {
            DocumentFormat::Hwpx => "HWPX",
            DocumentFormat::Hwp5 => "HWP 5.0",
            DocumentFormat::Hwp3 => "HWP 3.0",
        }
    }

    /// 매직 바이트 감지. zip(PK)은 HWPX, OLE 시그니처는 HWP 5.0,
    /// HWP 3.0 시그니처는 HWP 3.0.
    pub fn detect(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"PK\x03\x04") {
            Some(DocumentFormat::Hwpx)
        } else if bytes.starts_with(&OLE_SIGNATURE) {
            Some(DocumentFormat::Hwp5)
        } else if bytes.starts_with(super::hwp3::V30_SIGNATURE) {
            Some(DocumentFormat::Hwp3)
        } else {
            None
        }
    }
}

/// 형식별 파서가 내놓는 문서 모델 — parse 파이프라인의 유일한 입력 계약.
pub struct DocumentModel {
    pub format: DocumentFormat,
    /// 문서 순서대로 정렬된 섹션 루트(hp:hs) 트리.
    pub sections: Vec<NodeRef>,
    pub superscripts: SuperscriptCharPrs,
    /// 파서가 기록한 경고. Report.warnings로 노출되고 종료 코드에는
    /// 영향을 주지 않는다.
    pub warnings: Vec<String>,
}

/// 문서 파서 어댑터. 형식마다 하나씩 구현하고 `parser_for`가 고른다.
pub trait DocumentParser {
    fn format(&self) -> DocumentFormat;
    fn read(&self, bytes: &[u8], label: &str) -> Result<DocumentModel>;
}

/// HWPX 패키지 파서 — 기존 zip 읽기 경로(`hwpx.rs`)의 얇은 위임.
pub struct HwpxParser;

impl DocumentParser for HwpxParser {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Hwpx
    }

    fn read(&self, bytes: &[u8], label: &str) -> Result<DocumentModel> {
        Ok(DocumentModel {
            format: DocumentFormat::Hwpx,
            sections: super::hwpx::read_sections(bytes, label)?,
            superscripts: super::hwpx::read_superscript_charprs(bytes, label)?,
            warnings: Vec::new(),
        })
    }
}

pub use super::hwp::HwpParser;
pub use super::hwp3::Hwp3Parser;

/// 형식에 맞는 파서 어댑터. Wasm(웹 H2M 페이지)도 이진 HWP를 지원한다.
pub fn parser_for(format: DocumentFormat) -> Result<Box<dyn DocumentParser>> {
    match format {
        DocumentFormat::Hwpx => Ok(Box::new(HwpxParser)),
        DocumentFormat::Hwp5 => Ok(Box::new(HwpParser)),
        DocumentFormat::Hwp3 => Ok(Box::new(Hwp3Parser)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_hwpx_by_zip_magic() {
        let bytes = crate::shared::zip_read::test_fixtures::fixture_hwpx(&[]);
        assert_eq!(DocumentFormat::detect(&bytes), Some(DocumentFormat::Hwpx));
    }

    #[test]
    fn detects_hwp_by_ole_magic_regardless_of_extension() {
        let mut bytes = OLE_SIGNATURE.to_vec();
        bytes.extend_from_slice(b"whatever");
        assert_eq!(DocumentFormat::detect(&bytes), Some(DocumentFormat::Hwp5));
    }

    #[test]
    fn detects_hwp3_by_v30_signature() {
        let mut bytes = super::super::hwp3::V30_SIGNATURE.to_vec();
        bytes.extend_from_slice(b"body follows");
        assert_eq!(DocumentFormat::detect(&bytes), Some(DocumentFormat::Hwp3));
    }

    #[test]
    fn unknown_bytes_are_not_detected() {
        assert_eq!(DocumentFormat::detect(b"<xml/>"), None);
        assert_eq!(DocumentFormat::detect(b""), None);
    }

    #[test]
    fn hwpx_parser_delegates_to_zip_path() {
        let hs = r#"<?xml version="1.0" encoding="utf-8"?><hp:hs xmlns:hp="http://www.hancom.co.kr/hwpml/2011/paragraph"><hp:p><hp:run><hp:t>텍스트</hp:t></hp:run></hp:p></hp:hs>"#;
        let bytes =
            crate::shared::zip_read::test_fixtures::fixture_hwpx(&[("Contents/section0.xml", hs)]);
        let model = HwpxParser.read(&bytes, "sample.hwpx").unwrap();
        assert_eq!(model.format, DocumentFormat::Hwpx);
        assert_eq!(model.sections.len(), 1);
        assert!(model.warnings.is_empty());
    }
}
