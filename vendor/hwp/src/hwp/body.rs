use std::io::{Read, Seek};
use std::panic::{catch_unwind, AssertUnwindSafe};

use cfb::CompoundFile;

use super::{header::Header, section::Section};

#[derive(Debug)]
pub struct Body {
    pub sections: Vec<Section>,
}

fn section_or_skip<T: Read + Seek>(
    cfb: &mut CompoundFile<T>,
    name: String,
    header: &Header,
    distributed: bool,
) -> Option<Section> {
    // 손상 섹션(잘린 레코드 스트림 등)은 panic으로 죽는 대신 건너뛴다 —
    // 나머지 섹션의 본문은 살려야 부분 변환이라도 가능하다(2026-12 실측).
    let mut stream = cfb.open_stream(name).ok()?;
    let result = catch_unwind(AssertUnwindSafe(|| {
        if distributed {
            Section::from_distributed(&mut stream, header)
        } else {
            Section::from_stream(&mut stream, header)
        }
    }));
    result.ok()
}

impl Body {
    pub fn from_cfb<T: Read + Seek>(cfb: &mut CompoundFile<T>, header: &Header) -> Self {
        let body_text = cfb.read_storage("/BodyText").unwrap();
        let size = body_text.count();
        let mut sections: Vec<Section> = Vec::with_capacity(size);
        for i in 0..size {
            if let Some(section) =
                section_or_skip(cfb, format!("/BodyText/Section{}", i), header, false)
            {
                sections.push(section);
            }
        }
        Self { sections }
    }

    pub fn from_distributed<T: Read + Seek>(cfb: &mut CompoundFile<T>, header: &Header) -> Self {
        let view_text = cfb.read_storage("/ViewText").unwrap();
        let size = view_text.count();
        let mut sections: Vec<Section> = Vec::with_capacity(size);
        for i in 0..size {
            if let Some(section) =
                section_or_skip(cfb, format!("/ViewText/Section{}", i), header, true)
            {
                sections.push(section);
            }
        }
        Self { sections }
    }
}
