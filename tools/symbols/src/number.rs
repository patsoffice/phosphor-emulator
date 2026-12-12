//! The one rule for a number written as text.
//!
//! Text must carry `0x` or `$` and is hex. A bare digit string is refused,
//! because the tool cannot know which base the caller meant: `disasm --watch
//! 0:880001:w` once read `880001` as decimal, armed a watchpoint at
//! `$D6D81`, and reported zero hits without complaint. Refusing costs the
//! caller one retry; guessing cost a whole hunt.
//!
//! A caller with a native integer (a JSON number, a Rhai `int`) uses it as
//! is; this rule is only for text.

/// Parse `text` as a `0x`/`$` hex number. `what` names the argument in the
/// error.
pub fn hex_string(text: &str, what: &str) -> Result<u64, String> {
    let t = text.trim();
    let digits = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .or_else(|| t.strip_prefix('$'));
    match digits {
        Some(d) if !d.is_empty() => {
            let d = d.replace('_', "");
            u64::from_str_radix(&d, 16)
                .map_err(|_| format!("{what} {text:?} is not a hex number after its prefix"))
        }
        Some(_) => Err(format!("{what} {text:?} has a hex prefix but no digits")),
        None if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) => Err(format!(
            "{what} {text:?} is ambiguous: write \"0x{t}\" (or \"${t}\") for hex, or the \
             number {t} (no quotes) for decimal"
        )),
        None => Err(format!(
            "{what} {text:?} is not a number: use a plain number for decimal, or a string \
             starting with 0x or $ for hex"
        )),
    }
}
