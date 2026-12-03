use std::io::Cursor;

use super::char::{read_char, Char, CharControls};

#[derive(Debug, Clone)]
pub struct CharList {
    pub chars: Vec<Char>,
}

impl CharList {
    pub fn new() -> Self {
        let chars = vec![Char::CharControl(CharControls::ParaBreak)];
        Self { chars }
    }

    pub fn from_data(data: Vec<u8>, count: usize) -> Self {
        let mut chars = Vec::with_capacity(count as usize);
        let mut reader = Cursor::new(data);

        let mut i = 0;
        loop {
            if i >= count {
                break;
            }
            let char = read_char(&mut reader);
            match char {
                Char::CharCode(_) => {
                    i += 1;
                }
                // NOTE: (hwp-rs 패치) 일반 컨트롤 문자(줄나눔 등, 2바이트)는
                // 1글자 단위다. 8로 가산하면 문단 중간의 줄나눔 뒤 텍스트가
                // 잘린다. 확장/인라인 컨트롤(16바이트)만 8글자 단위다.
                Char::CharControl(_) => {
                    i += 1;
                }
                _ => {
                    i += 8;
                }
            };
            chars.push(char);
        }

        Self { chars }
    }

    /// 컨트롤 개수를 반환
    pub fn extend_control_count(&self) -> usize {
        self.chars.iter().fold(0, |result, char| match char {
            Char::ExtendedControl(_, _) => result + 1,
            _ => result,
        })
    }
}
