//! Translation from characters and key names to key codes of the US keymap.

use std::collections::HashMap;

use anyhow::{Context, Result, anyhow, bail};
use smithay::input::keyboard::{Keycode, Keysym, xkb};

pub(crate) const LAYOUT: &str = "us";

/// A key code, and whether Shift is needed to produce the wanted symbol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    pub code: Keycode,
    pub shift: bool,
}

pub(crate) struct KeyTable {
    keys: HashMap<Keysym, Key>,
    shift: Keycode,
}

impl KeyTable {
    pub fn new() -> Result<Self> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "",
            "",
            LAYOUT,
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .context("could not compile the US keymap")?;

        let mut keys = HashMap::new();
        // Unshifted symbols go first, so that they win over shifted duplicates.
        for (level, shift) in [(0, false), (1, true)] {
            for raw in keymap.min_keycode().raw()..=keymap.max_keycode().raw() {
                let code = Keycode::new(raw);
                if let [sym] = keymap.key_get_syms_by_level(code, 0, level) {
                    keys.entry(*sym).or_insert(Key { code, shift });
                }
            }
        }
        let shift = keys.get(&Keysym::Shift_L).context("the US keymap has no Shift key")?.code;
        Ok(Self { keys, shift })
    }

    pub fn shift(&self) -> Keycode {
        self.shift
    }

    /// Keys for each character of `text`. Fails before anything is typed if a
    /// character is not on the US layout.
    pub fn text(&self, text: &str) -> Result<Vec<Key>> {
        text.chars()
            .map(|c| {
                let sym = match c {
                    '\n' => Keysym::Return,
                    '\t' => Keysym::Tab,
                    c => xkb::utf32_to_keysym(c as u32),
                };
                self.keys
                    .get(&sym)
                    .copied()
                    .ok_or_else(|| anyhow!("character {c:?} is not on the US keyboard layout"))
            })
            .collect()
    }

    /// Key codes for a chord such as `ctrl+shift+s`, in press order.
    pub fn chord(&self, chord: &str) -> Result<Vec<Keycode>> {
        // `+` is also a key: "+" and "ctrl++" both end in it.
        let (modifiers, last) = match chord.strip_suffix('+') {
            Some(rest) => (rest.strip_suffix('+').unwrap_or(rest), "plus"),
            None => chord.rsplit_once('+').unwrap_or(("", chord)),
        };

        let mut codes = Vec::new();
        for name in modifiers.split('+').filter(|name| !name.is_empty()) {
            let sym = modifier(name).ok_or_else(|| anyhow!("unknown modifier {name:?}"))?;
            codes.push(self.lookup(sym, name)?.code);
        }
        let key = self.lookup(named_key(last)?, last)?;
        if key.shift && !codes.contains(&self.shift) {
            codes.push(self.shift);
        }
        codes.push(key.code);
        Ok(codes)
    }

    fn lookup(&self, sym: Keysym, name: &str) -> Result<Key> {
        self.keys
            .get(&sym)
            .copied()
            .ok_or_else(|| anyhow!("key {name:?} is not on the US keyboard layout"))
    }
}

fn modifier(name: &str) -> Option<Keysym> {
    Some(match name.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Keysym::Control_L,
        "shift" => Keysym::Shift_L,
        "alt" => Keysym::Alt_L,
        "super" | "meta" | "logo" => Keysym::Super_L,
        _ => return None,
    })
}

fn named_key(name: &str) -> Result<Keysym> {
    if let Some(sym) = modifier(name) {
        return Ok(sym);
    }
    let alias = match name.to_ascii_lowercase().as_str() {
        "enter" => "Return",
        "esc" => "Escape",
        "del" => "Delete",
        "pageup" => "Prior",
        "pagedown" => "Next",
        _ => name,
    };
    let mut chars = alias.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return Ok(xkb::utf32_to_keysym(c as u32));
    }
    for flags in [xkb::KEYSYM_NO_FLAGS, xkb::KEYSYM_CASE_INSENSITIVE] {
        let sym = xkb::keysym_from_name(alias, flags);
        if sym != Keysym::NoSymbol {
            return Ok(sym);
        }
    }
    bail!("unknown key {name:?}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_uses_shift_only_when_needed() {
        let table = KeyTable::new().unwrap();
        let keys = table.text("aA1!").unwrap();
        assert_eq!(keys[0].code, keys[1].code);
        assert_eq!(keys[2].code, keys[3].code);
        let shifts: Vec<_> = keys.iter().map(|key| key.shift).collect();
        assert_eq!(shifts, [false, true, false, true]);
    }

    #[test]
    fn text_rejects_characters_outside_the_layout() {
        assert!(KeyTable::new().unwrap().text("caf\u{e9}").is_err());
    }

    #[test]
    fn chords() {
        let table = KeyTable::new().unwrap();
        assert_eq!(table.chord("ctrl+shift+s").unwrap().len(), 3);
        assert_eq!(table.chord("ctrl+S").unwrap().len(), 3);
        assert_eq!(table.chord("Enter").unwrap(), table.chord("return").unwrap());
        assert_eq!(table.chord("+").unwrap(), table.chord("shift+=").unwrap());
        assert_eq!(table.chord("ctrl++").unwrap().len(), 3);
        assert!(table.chord("hyper+x").is_err());
        assert!(table.chord("nosuchkey").is_err());
        assert!(table.chord("").is_err());
    }
}
