use crate::env_util::getenv_bool;
use crate::locale_util::is_locale_utf8;
use std::sync::OnceLock;

macro_rules! glyphs {
    ($($name:ident $ascii:literal $utf8:literal)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum Glyph { $($name),* }

        impl Glyph {
            pub const ALL: &'static [Glyph] = &[$(Glyph::$name),*];

            const fn drawings(self) -> (&'static str, &'static str) {
                match self { $(Glyph::$name => ($ascii, $utf8)),* }
            }
        }
    };
}

glyphs! {
    Space " " " "
    TreeVertical "| " "│ "
    TreeBranch "|-" "├─"
    TreeRight "`-" "└─"
    TreeSpace "  " "  "
    TreeTop ",-" "┌─"
    VerticalDotted ":" "┆"
    HorizontalDotted "-" "┄"
    HorizontalFat "=" "━"
    TriangularBullet ">" "‣"
    BlackCircle "*" "●"
    WhiteCircle "*" "○"
    MultiplicationSign "x" "×"
    CircleArrow "*" "↻"
    Bullet "*" "•"
    Mu "u" "μ"
    CheckMark "+" "✓"
    CrossMark "-" "✗"
    LightShade "-" "░"
    DarkShade "X" "▒"
    FullBlock "#" "█"
    Sigma "S" "Σ"
    ArrowUp "^" "↑"
    ArrowDown "v" "↓"
    ArrowLeft "<-" "←"
    ArrowRight "->" "→"
    Ellipsis "..." "…"
    ExternalLink "[LNK]" "[🡕]"
    EcstaticSmiley ":-]" "😇"
    HappySmiley ":-}" "😀"
    SlightlyHappySmiley ":-)" "🙂"
    NeutralSmiley ":-|" "😐"
    SlightlyUnhappySmiley ":-(" "🙁"
    UnhappySmiley ":-{" "😨"
    DepressedSmiley ":-[" "🤢"
    LockAndKey "o-," "🔐"
    Touch "O=" "👆"
    Recycling "~" "♻\u{fe0f}"
    Download "\\" "⤵\u{fe0f}"
    Sparkles "*" "✨"
    LowBattery "!" "🪫"
    WarningSign "!" "⚠\u{fe0f}"
    ComputerDisk "o" "💽"
    World "W" "🌍"
    RedCircle "o" "🔴"
    OrangeCircle "o" "🟠"
    YellowCircle "o" "🟡"
    BlueCircle "o" "🔵"
    GreenCircle "o" "🟢"
    Superhero "S" "🦸"
    Pumpkin "P" "🎃"
    Idcard "@" "🪪"
    Home "^" "🏠"
    Rocket "^" "🚀"
    Broom "/" "🧹"
    Keyboard "K" "⌨\u{fe0f}"
    Clock "O" "🕗"
    Label "L" "🏷\u{fe0f}"
    Shell "$" "🐚"
}

pub fn emoji_enabled() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        getenv_bool("SYSTEMD_EMOJI").unwrap_or_else(|_| {
            std::env::var("TERM").is_ok_and(|term| !matches!(term.as_str(), "dumb" | "linux"))
                && is_locale_utf8()
        })
    })
}

pub fn glyph_full(code: Glyph, force_utf: bool) -> &'static str {
    let (ascii, utf8) = code.drawings();
    // The emojis start here.
    let enabled = || {
        if code >= Glyph::EcstaticSmiley {
            emoji_enabled()
        } else {
            is_locale_utf8()
        }
    };
    if force_utf || enabled() { utf8 } else { ascii }
}

pub fn glyph(code: Glyph) -> &'static str {
    glyph_full(code, false)
}

pub fn optional_glyph(code: Glyph) -> &'static str {
    if emoji_enabled() { glyph(code) } else { "" }
}

pub fn glyph_check_mark(b: bool) -> &'static str {
    glyph(if b {
        Glyph::CheckMark
    } else {
        Glyph::CrossMark
    })
}

pub fn glyph_check_mark_space(b: bool) -> &'static str {
    if b { glyph(Glyph::CheckMark) } else { " " }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glyphs_have_both_forms() {
        assert_eq!(Glyph::ALL.len(), 59);
        assert_eq!(Glyph::ALL.last(), Some(&Glyph::Shell));
        assert_eq!(glyph_full(Glyph::Ellipsis, true), "…");
        assert_eq!(glyph_full(Glyph::TreeRight, true), "└─");
        for g in Glyph::ALL {
            assert!(g.drawings().0.is_ascii());
            assert!(!glyph(*g).is_empty());
        }
    }
}
