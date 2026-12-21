//! Names that come from a phone are labels. These functions make them safe to store and show.

const MAX_BYTES: usize = 200;
const MAX_EXTENSION: usize = 20;

/// Anything invisible or able to reorder the text around it.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{AD}' | '\u{61C}' | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}' | '\u{FEFF}' | '\u{E0000}'..='\u{E007F}'
        )
}

/// Device names of Windows, which the drives that people copy files to may still honour.
fn reserved(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or_default().trim_end();
    let base = base.to_uppercase();
    let numbered = |prefix: &str| {
        base.strip_prefix(prefix).is_some_and(|rest| {
            let mut digits = rest.chars();
            let digit = digits
                .next()
                .is_some_and(|c| matches!(c, '1'..='9' | '¹' | '²' | '³'));
            digit && digits.next().is_none()
        })
    };
    matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || numbered("COM")
        || numbered("LPT")
}

/// One path component that is safe on Linux and on the drives people copy files to.
pub fn safe_name(input: &str) -> String {
    let cleaned: String = input
        .chars()
        .filter(|&c| !hidden(c))
        .map(|c| if "/\\:*?\"<>|".contains(c) { '_' } else { c })
        .collect();
    let mut name = cleaned
        .trim_start_matches(|c: char| c == '.' || c.is_whitespace())
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace())
        .to_owned();
    if name.starts_with('-') {
        name.replace_range(..1, "_");
    }
    if reserved(&name) {
        name.insert(0, '_');
    }
    if name.len() > MAX_BYTES {
        name = shorten(&name);
    }
    // Cutting can leave a dot or a space at the end.
    name.truncate(name.trim_end_matches(['.', ' ']).len());
    if name.is_empty() { "file".into() } else { name }
}

/// Cuts the stem so that the extension and UTF-8 stay whole.
fn shorten(name: &str) -> String {
    let (stem, extension) = match name.rfind('.') {
        Some(at) if at > 0 && name.len() - at <= MAX_EXTENSION => name.split_at(at),
        _ => (name, ""),
    };
    let mut end = MAX_BYTES - extension.len();
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{extension}", stem[..end].trim_end())
}

/// A short single-line display text, for example the name of a phone.
pub fn label(input: &str, fallback: &str) -> String {
    let text: String = input.chars().filter(|&c| !hidden(c)).collect();
    let text: String = text.trim().chars().take(64).collect();
    if text.is_empty() {
        fallback.into()
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_names_become_one_component() {
        for input in [
            "../../etc/passwd",
            "a/b\\c",
            "..",
            ".",
            "",
            "   ",
            ".bashrc",
            "evil\u{202E}gpj.exe",
            "nul\0byte",
            "CON",
            "com1.txt",
            "lpt9",
            "-rf",
            "COM¹",
            "com².txt",
            "LPT³",
            "a:b*c?.txt",
        ] {
            let name = safe_name(input);
            assert!(!name.is_empty(), "{input:?}");
            assert!(!name.contains(['/', '\\', '\0', '\u{202E}']), "{input:?}");
            assert!(!name.starts_with(['.', '-']), "{input:?}");
            assert!(!reserved(&name), "{input:?}");
        }
        assert_eq!(safe_name("IMG_0001.HEIC"), "IMG_0001.HEIC");
        assert_eq!(
            safe_name("Urlaub – Übersicht 🏖.jpg"),
            "Urlaub – Übersicht 🏖.jpg"
        );
    }

    #[test]
    fn long_names_keep_extension_and_utf8() {
        let name = safe_name(&format!("{}.jpeg", "é".repeat(300)));
        assert!(name.len() <= MAX_BYTES);
        assert!(name.ends_with(".jpeg"));
        let name = safe_name(&"🏖".repeat(100));
        assert!(name.len() <= MAX_BYTES);
        assert!(safe_name(&"a".repeat(500)).len() <= MAX_BYTES);
        // The cut falls right behind a dot, and the extension is too long to be kept.
        let name = safe_name(&format!("{}.{}", "a".repeat(199), "b".repeat(30)));
        assert!(!name.ends_with('.'), "{name}");
        assert!(name.len() <= MAX_BYTES);
    }
}
