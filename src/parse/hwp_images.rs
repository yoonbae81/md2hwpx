//! 이진 HWP 5.0의 내장 이미지(BinData) 추출 API.
//!
//! 텍스트가 전혀 없고 스캔 이미지로만 구성된 문서(실측: 2026-12 quarantine
//! 샘플)는 `hwp5_to_markdown_bytes`가 빈 마크다운을 내놓는다 — 본문은
//! 이미지 OCR로 얻어야 하므로, conv 어댑터가 이 API로 원본 이미지 바이트를
//! 꺼내 OCR 파이프라인에 넘긴다. 이미지는 압축 해제된 원본 바이트 그대로다.

use crate::shared::error::{AppError, Result};

/// 문서에 내장된 이미지 파일(name = BinData 스트림 이름, 예: `BIN0001.bmp`).
pub struct ExtractedImage {
    pub name: String,
    pub data: Vec<u8>,
}

/// 이진 HWP 5.0 문서에 내장된 모든 이미지를 추출한다.
pub fn hwp5_images(bytes: &[u8]) -> Result<Vec<ExtractedImage>> {
    // hwp 크레이트는 잘못된 입력에서 panic한다 — read 경로와 동일하게
    // catch_unwind로 한 줄 오류로 바꾼다.
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        hwp::hwp::HWP::from_bytes(bytes)
    }));
    std::panic::set_hook(previous_hook);
    let doc = parsed.map_err(|_| {
        AppError("cannot parse HWP binary document (encrypted, distributed, or unsupported version)".to_string())
    })?;
    Ok(doc
        .bin_data
        .into_iter()
        .map(|f| ExtractedImage { name: f.name, data: f.data })
        .collect())
}
