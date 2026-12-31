//! Key presses named by a request instead of produced by a keyboard.
//! Without a keyboard to ask, layout data describes a US one.
use crate::engine::Engine;
use anyhow::Context as _;
use gmux_protocol::transport::{KeyAction, KeyLayout};

// Modifier bits as the frontend protocol sends them.
const SHIFT: u16 = 1 << 0;
const CONTROL: u16 = 1 << 1;
const ALT: u16 = 1 << 2;
const SUPER: u16 = 1 << 3;

/// Characters on consecutive evdev codes, without and with Shift.
const US_ROWS: [(u16, &str, &str); 5] = [
    (2, "1234567890-=", "!@#$%^&*()_+"),
    (16, "qwertyuiop[]", "QWERTYUIOP{}"),
    (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
    (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
    (57, " ", " "),
];

/// Request names and the encoder's names for the same keys.
const NAMED: [(&str, &str); 14] = [
    ("enter", "Return"),
    ("escape", "Escape"),
    ("tab", "Tab"),
    ("backspace", "BackSpace"),
    ("insert", "Insert"),
    ("delete", "Delete"),
    ("up", "Up"),
    ("down", "Down"),
    ("left", "Left"),
    ("right", "Right"),
    ("home", "Home"),
    ("end", "End"),
    ("page-up", "Page_Up"),
    ("page-down", "Page_Down"),
];

#[derive(Debug, Default)]
struct KeyPress {
    name: String,
    layout: KeyLayout,
    mods: u16,
    text: String,
}

impl KeyPress {
    /// Parse a key such as `ctrl+c`, `page-up`, `:`, or `ctrl++`.
    fn parse(input: &str) -> anyhow::Result<Self> {
        // A final + is the key itself when nothing or another + precedes it.
        let (modifiers, key) = match input.strip_suffix('+') {
            Some("") => (None, "+"),
            Some(rest) if rest.ends_with('+') => (rest.strip_suffix('+'), "+"),
            _ => input
                .rsplit_once('+')
                .map_or((None, input), |(modifiers, key)| (Some(modifiers), key)),
        };
        let mut mods = 0;
        for modifier in modifiers.into_iter().flat_map(|names| names.split('+')) {
            mods |= match modifier.to_ascii_lowercase().as_str() {
                "shift" => SHIFT,
                "ctrl" => CONTROL,
                "alt" => ALT,
                "super" => SUPER,
                _ => anyhow::bail!(
                    "Unknown modifier {modifier:?} in key {input:?}; use ctrl, alt, shift, or super"
                ),
            };
        }
        let mut chars = key.chars();
        if let (Some(character), None) = (chars.next(), chars.next())
            && !character.is_control()
        {
            return Ok(Self::character(character, mods));
        }
        let name = key.to_ascii_lowercase();
        if name == "space" {
            return Ok(Self::character(' ', mods));
        }
        let name = NAMED
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, name)| (*name).to_owned())
            .or_else(|| {
                let number = name.strip_prefix('f')?;
                let valid = !number.starts_with('0') && matches!(number.parse::<u8>(), Ok(1..=25));
                valid.then(|| format!("F{number}"))
            })
            .with_context(|| {
                format!(
                    "Unknown key {input:?}; use a single character, space, f1 to f25, {}",
                    NAMED.map(|(name, _)| name).join(", ")
                )
            })?;
        Ok(Self {
            name,
            mods,
            ..Self::default()
        })
    }

    fn character(character: char, mut mods: u16) -> Self {
        // Shortcuts are often written with a capital letter that does not mean Shift.
        let character = if mods == 0 {
            character
        } else {
            single(character.to_lowercase(), character)
        };
        let (physical, unshifted, shifted) = US_ROWS
            .iter()
            .find_map(|&(first, plain, shifted)| {
                (first..)
                    .zip(plain.chars().zip(shifted.chars()))
                    .find(|&(_, (plain, shifted))| character == plain || character == shifted)
                    .map(|(physical, (plain, shifted))| (physical, plain, shifted))
            })
            .unwrap_or_else(|| {
                // No US key has this character, so its physical key is unknown.
                // Only a reversible case pair counts, so the character stays itself.
                let lower = single(character.to_lowercase(), character);
                if single(lower.to_uppercase(), lower) == character {
                    (0, lower, character)
                } else {
                    let upper = single(character.to_uppercase(), character);
                    (0, character, upper)
                }
            });
        if character != unshifted {
            mods |= SHIFT;
        }
        let text = if mods & SHIFT == 0 {
            unshifted
        } else {
            shifted
        };
        Self {
            name: String::new(),
            layout: KeyLayout {
                physical,
                unshifted: unshifted.into(),
                consumed_mods: if text == unshifted { 0 } else { SHIFT },
                modifier: false,
            },
            mods,
            text: text.into(),
        }
    }
}

/// The only character of a case mapping, or the original if it maps to several.
fn single(mut mapping: impl Iterator<Item = char>, original: char) -> char {
    match (mapping.next(), mapping.next()) {
        (Some(mapped), None) => mapped,
        _ => original,
    }
}

/// Encode every key in order for the terminal's current modes, or fail without a
/// partial result. Programs that asked for release events get one after each press.
pub(super) fn encode(engine: &mut Engine, keys: &[String]) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(!keys.is_empty(), "Specify at least one key");
    let mut bytes = Vec::new();
    for key in keys {
        let key = KeyPress::parse(key)?;
        for (action, text) in [
            (KeyAction::Press, key.text.as_str()),
            (KeyAction::Release, ""),
        ] {
            bytes.extend(engine.encode_key(&key.name, key.layout, key.mods, action, text)?);
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_in(modes: &str, keys: &[&str]) -> String {
        let mut engine = Engine::new().unwrap();
        engine.write(modes.as_bytes());
        let keys: Vec<_> = keys.iter().map(|key| (*key).to_owned()).collect();
        String::from_utf8(encode(&mut engine, &keys).unwrap()).unwrap()
    }

    #[test]
    fn named_keys_follow_the_programs_keyboard_modes() {
        for (modes, keys, expected) in [
            ("", &["ctrl+c"][..], "\x03"),
            ("", &["Ctrl+C"], "\x03"),
            ("", &["escape", ":", "w", "q", "ENTER"], "\x1b:wq\r"),
            ("", &["A", "shift+a", "a", "shift+1", "é", "É"], "AAa!éÉ"),
            ("", &["ẞ", "ß", "ǅ", "shift+é", "界"], "ẞßǅÉ界"),
            ("", &["+", "shift++", "alt++", "space"], "++\x1b+ "),
            ("", &["alt+x", "ctrl+space", "shift+tab"], "\x1bx\0\x1b[Z"),
            ("", &["backspace", "delete", "insert"], "\x7f\x1b[3~\x1b[2~"),
            ("", &["Page-Up", "page-down"], "\x1b[5~\x1b[6~"),
            ("", &["up", "ctrl+right", "home"], "\x1b[A\x1b[1;5C\x1b[H"),
            ("\x1b[?1h", &["up", "home", "end"], "\x1bOA\x1bOH\x1bOF"),
            ("", &["f1", "F5", "f12"], "\x1bOP\x1b[15~\x1b[24~"),
            // Kitty: disambiguate, then also report releases, then everything.
            (
                "\x1b[=1u",
                &["ctrl+c", "escape", "a"],
                "\x1b[99;5u\x1b[27ua",
            ),
            (
                "\x1b[=3u",
                &["ctrl+c", "up"],
                "\x1b[99;5u\x1b[99;5:3u\x1b[1;1:1A\x1b[1;1:3A",
            ),
            (
                "\x1b[=31u",
                &[":", "enter"],
                "\x1b[59:58;2;58u\x1b[59;2:3u\x1b[13u\x1b[13;1:3u",
            ),
        ] {
            assert_eq!(encode_in(modes, keys), expected, "{modes:?} {keys:?}");
        }
    }

    #[test]
    fn unknown_keys_are_reported() {
        let mut engine = Engine::new().unwrap();
        for (key, reason) in [
            ("", "Unknown key"),
            ("wq", "Unknown key"),
            ("ctrl+", "Unknown key"),
            ("f0", "Unknown key"),
            ("f26", "Unknown key"),
            ("\n", "Unknown key"),
            ("hyper+a", "Unknown modifier \"hyper\""),
            ("+a", "Unknown modifier \"\""),
        ] {
            let error = encode(&mut engine, &["a".into(), key.into()]).unwrap_err();
            assert!(error.to_string().contains(reason), "{key:?}: {error}");
        }
        assert!(encode(&mut engine, &[]).is_err());
    }
}
