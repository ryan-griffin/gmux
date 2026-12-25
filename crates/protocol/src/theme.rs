// Adwaita and Adwaita Dark, from the theme collection distributed with Ghostty:
// https://github.com/mbadolato/iTerm2-Color-Schemes/tree/master/ghostty
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct Theme {
    pub dark: bool,
    pub background: [u8; 3],
    pub foreground: [u8; 3],
    pub cursor: [u8; 3],
    pub selection_background: [u8; 3],
    pub selection_foreground: [u8; 3],
    pub palette: [[u8; 3]; 16],
}

const fn rgb(hex: u32) -> [u8; 3] {
    [(hex >> 16) as u8, (hex >> 8) as u8, hex as u8]
}

impl Theme {
    pub fn adwaita(dark: bool) -> Self {
        if dark {
            Self {
                dark,
                background: rgb(0x1c1c1f),
                foreground: rgb(0xffffff),
                cursor: rgb(0xffffff),
                selection_background: rgb(0xffffff),
                selection_foreground: rgb(0x1c1c1f),
                palette: [
                    0x241f31, 0xc01c28, 0x2ec27e, 0xf5c211, 0x1e78e4, 0x9841bb, 0x0ab9dc, 0xc0bfbc,
                    0x5e5c64, 0xed333b, 0x57e389, 0xf8e45c, 0x51a1ff, 0xc061cb, 0x4fd2fd, 0xf6f5f4,
                ]
                .map(rgb),
            }
        } else {
            Self {
                dark,
                background: rgb(0xffffff),
                foreground: rgb(0x1d1d20),
                cursor: rgb(0x1d1d20),
                selection_background: rgb(0x1d1d20),
                selection_foreground: rgb(0xffffff),
                palette: [
                    0x1d1d20, 0xc01c28, 0x26a269, 0xa2734c, 0x12488b, 0xa347ba, 0x2aa1b3, 0xc2c2c2,
                    0x5d5d5d, 0xf66151, 0x33d17a, 0xe9ad0c, 0x2a7bde, 0xc061cb, 0x33c7de, 0xffffff,
                ]
                .map(rgb),
            }
        }
    }
}
