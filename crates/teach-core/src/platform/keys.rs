//! Tên phím ↔ mã virtual-key, và tổ hợp phím dạng `Ctrl+Alt+P` (settings, bước `hotkey` của skill).

const NAMED: [(&str, u16); 32] = [
    ("Backspace", 0x08),
    ("Tab", 0x09),
    ("Enter", 0x0D),
    ("Pause", 0x13),
    ("CapsLock", 0x14),
    ("Esc", 0x1B),
    ("Space", 0x20),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("End", 0x23),
    ("Home", 0x24),
    ("Left", 0x25),
    ("Up", 0x26),
    ("Right", 0x27),
    ("Down", 0x28),
    ("PrintScreen", 0x2C),
    ("Insert", 0x2D),
    ("Delete", 0x2E),
    ("Apps", 0x5D),
    ("Num*", 0x6A),
    ("Num+", 0x6B),
    ("Num-", 0x6D),
    ("Num.", 0x6E),
    ("Num/", 0x6F),
    (";", 0xBA),
    ("=", 0xBB),
    (",", 0xBC),
    ("-", 0xBD),
    (".", 0xBE),
    ("/", 0xBF),
    ("`", 0xC0),
    ("'", 0xDE),
];

const ALIASES: [(&str, u16); 7] =
    [("Escape", 0x1B), ("Return", 0x0D), ("Del", 0x2E), ("Ins", 0x2D), ("PgUp", 0x21), ("PgDn", 0x22), ("Menu", 0x5D)];

const BRACKETS: [(&str, u16); 3] = [("[", 0xDB), ("\\", 0xDC), ("]", 0xDD)];

pub const VK_SHIFT: u16 = 0x10;
pub const VK_CONTROL: u16 = 0x11;
pub const VK_MENU: u16 = 0x12;
pub const VK_LWIN: u16 = 0x5B;
pub const VK_RWIN: u16 = 0x5C;

/// Phím bổ trợ (gồm biến thể trái/phải) → bit trong [`Mods`].
pub fn modifier(vk: u16) -> Option<Mods> {
    match vk {
        0x10 | 0xA0 | 0xA1 => Some(Mods::SHIFT),
        0x11 | 0xA2 | 0xA3 => Some(Mods::CTRL),
        0x12 | 0xA4 | 0xA5 => Some(Mods::ALT),
        0x5B | 0x5C => Some(Mods::WIN),
        _ => None,
    }
}

/// Tên hiển thị của phím không phải phím bổ trợ.
pub fn name(vk: u16) -> Option<String> {
    match vk {
        0x30..=0x39 | 0x41..=0x5A => Some(char::from(vk as u8).to_string()),
        0x60..=0x69 => Some(format!("Num{}", vk - 0x60)),
        0x70..=0x87 => Some(format!("F{}", vk - 0x6F)),
        _ => NAMED.iter().chain(&BRACKETS).find(|(_, v)| *v == vk).map(|(n, _)| (*n).to_owned()),
    }
}

pub fn vk(name: &str) -> Option<u16> {
    let n = name.trim();
    let mut chars = n.chars();
    if let (Some(c), None) = (chars.next(), chars.clone().next())
        && c.is_ascii_alphanumeric()
    {
        return Some(c.to_ascii_uppercase() as u16);
    }
    if let Some(f) = n.strip_prefix(['F', 'f']).and_then(|d| d.parse::<u16>().ok()).filter(|f| (1..=24).contains(f)) {
        return Some(0x6F + f);
    }
    if let Some(d) = n.strip_prefix("Num").and_then(|d| d.parse::<u16>().ok()).filter(|d| *d <= 9) {
        return Some(0x60 + d);
    }
    NAMED.iter().chain(&ALIASES).chain(&BRACKETS).find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| *v)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Mods(u8);

impl Mods {
    pub const NONE: Mods = Mods(0);
    pub const CTRL: Mods = Mods(1);
    pub const ALT: Mods = Mods(2);
    pub const SHIFT: Mods = Mods(4);
    pub const WIN: Mods = Mods(8);

    pub fn contains(self, m: Mods) -> bool {
        self.0 & m.0 == m.0
    }

    pub fn with(self, m: Mods, on: bool) -> Mods {
        if on { Mods(self.0 | m.0) } else { Mods(self.0 & !m.0) }
    }

    pub fn union(self, other: Mods) -> Mods {
        Mods(self.0 | other.0)
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Có Ctrl, Alt hoặc Win (Shift + phím là gõ chữ, không phải phím tắt).
    pub fn is_command(self) -> bool {
        self.0 & (Mods::CTRL.0 | Mods::ALT.0 | Mods::WIN.0) != 0
    }

    /// Mã virtual-key của từng phím bổ trợ, theo thứ tự nhấn Ctrl, Alt, Shift, Win.
    pub fn vks(self) -> Vec<u16> {
        [(Mods::CTRL, VK_CONTROL), (Mods::ALT, VK_MENU), (Mods::SHIFT, VK_SHIFT), (Mods::WIN, VK_LWIN)]
            .into_iter()
            .filter(|(m, _)| self.contains(*m))
            .map(|(_, v)| v)
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Combo {
    pub mods: Mods,
    pub vk: u16,
}

impl Combo {
    /// `Ctrl+Alt+P`, `ctrl + shift + f5`; đúng một phím chính, không phân biệt hoa thường và khoảng trắng.
    pub fn parse(s: &str) -> Option<Combo> {
        let mut mods = Mods::default();
        let mut key = None;
        let parts: Vec<&str> = if s.trim() == "+" { vec!["+"] } else { s.split('+').map(str::trim).collect() };
        for p in parts {
            let m = match p.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => Some(Mods::CTRL),
                "alt" => Some(Mods::ALT),
                "shift" => Some(Mods::SHIFT),
                "win" | "windows" | "meta" => Some(Mods::WIN),
                _ => None,
            };
            match m {
                Some(m) => mods = mods.with(m, true),
                None if key.is_none() => key = Some(vk(p)?),
                None => return None,
            }
        }
        Some(Combo { mods, vk: key? })
    }
}

impl std::fmt::Display for Combo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (m, n) in [(Mods::CTRL, "Ctrl"), (Mods::ALT, "Alt"), (Mods::SHIFT, "Shift"), (Mods::WIN, "Win")] {
            if self.mods.contains(m) {
                write!(f, "{n}+")?;
            }
        }
        f.write_str(&name(self.vk).unwrap_or_else(|| format!("0x{:02X}", self.vk)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos_round_trip() {
        for s in [
            "Ctrl+Alt+Esc",
            "Ctrl+Alt+P",
            "Ctrl+S",
            "Alt+F4",
            "Ctrl+Shift+Num5",
            "Win+D",
            "Ctrl+Alt+Delete",
            "Shift+Tab",
            "Ctrl+]",
        ] {
            assert_eq!(Combo::parse(s).unwrap().to_string(), s);
        }
        assert_eq!(Combo::parse(" ctrl + alt + escape ").unwrap().to_string(), "Ctrl+Alt+Esc");
        assert_eq!(Combo::parse("alt+CTRL+p"), Combo::parse("Ctrl+Alt+P"));
        assert_eq!(Combo::parse("Ctrl+Alt"), None);
        assert_eq!(Combo::parse("Ctrl+A+B"), None);
        assert_eq!(Combo::parse("Ctrl+Bogus"), None);
        assert_eq!(Combo::parse("F25"), None);
        assert!(Combo::parse("Ctrl+Alt+P").unwrap().mods.is_command());
        assert!(!Combo::parse("Shift+A").unwrap().mods.is_command());
        assert_eq!(modifier(0xA3), Some(Mods::CTRL));
        assert_eq!(Combo::parse("Ctrl+Shift+Alt+Win+X").unwrap().mods.vks(), [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN]);
    }
}
